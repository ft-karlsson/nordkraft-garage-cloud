# Volume quotas

Every persistent volume has a size (`volume_size`, default 1g). Until this
change the size was only bookkeeping: the controller stored it and counted it
against the plan, but the node created a plain directory on its own disk, so
`df` inside a container showed the whole node and one tenant could fill it.

The node now enforces the size with an **XFS project quota** per volume.

## How it works

- Every volume directory is one XFS project: the agent gives it a project id
  with the inherit flag, and gives the project a hard block limit of the
  requested size. The kernel enforces it. The id and the limit are stored in
  the filesystem and survive reboots.
- `df` inside the container shows the limit as the filesystem size. XFS
  reports a project quota through `statfs`, and virtiofsd (Kata) passes
  `statfs` through.
- A write past the limit fails with `ENOSPC` inside that volume only. The
  node, the agent and other tenants are not affected.
- Next to each volume's `data` directory the agent keeps a `quota.json`
  (project id, size, container). It is outside the bind mount. At start the
  agent re-applies every limit from these sidecars, which also restores
  quotas after a copy to a new filesystem (rsync and tar do not carry project
  ids).
- The size travels with the deploy: `ContainerAssignment` carries
  `volume_size`, and an upgrade re-applies the size from the stored config.
  Growing a volume is `nordkraft upgrade` with a larger `volume_size`.
  Shrinking below current usage is allowed but writes fail until usage fits.

## Requirements

`/var/lib/nordkraft` must sit on an **XFS** filesystem mounted with
**`prjquota`**, and `xfsprogs` must be installed (`xfs_quota`, `xfs_io`).
`findmnt -T /var/lib/nordkraft -o FSTYPE,OPTIONS` should show `xfs` and
`prjquota`.

`VOLUME_QUOTA` in `/etc/nordkraft/config.env` decides what the agent does
when that is not the case:

| value | behaviour |
|---|---|
| `auto` (default) | enforce where possible; otherwise log a warning per volume and deploy without a limit |
| `required` | refuse any deploy with persistence that cannot be limited |
| `off` | never touch quotas (dev nodes) |

Production nodes run `required` once migrated. Self-hosted nodes keep `auto`.

## Migrating a node to XFS

One maintenance window per node. Containers with volumes are down while the
data is copied; nothing else is touched. Take a backup of the Postgres
database and of the volumes (`nordkraft backup` per container, or a tar of
`/var/lib/nordkraft`) before you start.

### Node with LVM (dellopt1)

```bash
# 0. Room in the volume group?
vgs

# 1. Stop workloads and the agent
systemctl stop nordkraft-node
nerdctl ps -q | xargs -r nerdctl stop

# 2. New logical volume, XFS
lvcreate -L 200G -n nordkraft <vg>
mkfs.xfs -L nordkraft /dev/<vg>/nordkraft

# 3. Copy the data (preserve everything the files carry)
mkdir -p /mnt/nk-new
mount -o prjquota /dev/<vg>/nordkraft /mnt/nk-new
rsync -aHAXS --numeric-ids /var/lib/nordkraft/ /mnt/nk-new/
umount /mnt/nk-new

# 4. Swap the mount
mv /var/lib/nordkraft /var/lib/nordkraft.old
mkdir /var/lib/nordkraft
echo "LABEL=nordkraft /var/lib/nordkraft xfs defaults,prjquota 0 2" >> /etc/fstab
mount /var/lib/nordkraft
findmnt -T /var/lib/nordkraft -o SOURCE,FSTYPE,OPTIONS   # xfs ... prjquota

# 5. Never start the agent without the mount: without this guard a missing
#    mount would make it create volumes on the root filesystem underneath.
mkdir -p /etc/systemd/system/nordkraft-node.service.d
printf '[Unit]\nRequiresMountsFor=/var/lib/nordkraft\n' \
  > /etc/systemd/system/nordkraft-node.service.d/mount.conf
systemctl daemon-reload

# 6. Packages and config
apt-get install -y xfsprogs
sed -i 's/^VOLUME_QUOTA=.*/VOLUME_QUOTA=required/' /etc/nordkraft/config.env \
  || echo VOLUME_QUOTA=required >> /etc/nordkraft/config.env

# 7. Start, and watch the reconcile
systemctl start nordkraft-node
journalctl -u nordkraft-node -f | grep -E "Volume quota"
```

Only the containers with volumes have to be stopped (the others do not
touch the data directory); run the rsync once while they still run, then
stop them and rsync again with `--delete` so the outage is the second,
short pass. Compare `find | wc -l` and `du -sb` of source and copy before
the swap. Done on dellopt1 2026-11-28: 2.2 GB, about two minutes of
downtime for five containers.

Keep `/var/lib/nordkraft.old` until the volumes have been checked; then
remove it.

The LVM snapshot path of `nordkraft backup` keeps working: it snapshots the
new logical volume and mounts it with `nouuid`.

### Node without LVM (Raspberry Pi on an SD card or USB disk)

Same steps, with a partition or a whole disk in place of the logical volume:
`mkfs.xfs -L nordkraft /dev/sdX1`. If there is no spare partition, move the
data to a USB disk formatted XFS. Do not reformat the root filesystem in
place.

### Volumes that predate this change

Volumes created before the agent knew about quotas have no `quota.json`, so
the start-up reconcile leaves them alone. They get their limit the first
time their container is upgraded (`nordkraft upgrade` resends the stored
config, including `volume_size`). Run that once per legacy container after
the migration; the container restarts, the data stays.

## Checking

```bash
# On the node: every project, used vs. hard limit (KiB)
xfs_quota -x -c "report -p -h" /var/lib/nordkraft

# Which project a volume belongs to
xfs_io -r -c lsproj /var/lib/nordkraft/users/<slot>/volumes/<container>/data

# From inside a container
nordkraft shell <container> -- df -h /data
```

## Rootfs: writes outside the volume

The project quota covers the volume only. Everything a container writes
elsewhere (`/tmp`, `/var/log`, a path the app was not told to put on the
volume) goes to the container's own writable layer. With containerd's default
overlayfs snapshotter that layer is a plain directory under
`/var/lib/containerd` on the node's root disk, shared by every container and
without a limit. A container without persistence has only this space, so one
runaway log could fill the node's root disk.

The node caps it with containerd's **EROFS snapshotter in block mode**: the
writable layer of every container is a sparse block file of a fixed size
(`rwlayer.img`, ext4 inside), created by containerd's mount manager when the
container starts. The kernel enforces the size, `df /` inside the container
shows it, and a write past it fails with `ENOSPC` in that container alone.
Under Kata the image layers and the writable block are passed to the guest as
block devices and the overlay is built inside the VM; the volume still comes
in over virtio-fs. The limit is one value per node (`default_size`), not per
container: rootfs is ephemeral and tenants pay for volumes, so one platform
default is enough. A per-container size (`containerd.io/snapshot/max-size`)
is an open containerd pull request and not used here.

I chose this over a project quota on the overlay upper directory because it
is containerd's own mechanism and needs no agent code beyond one flag;
Docker's `--storage-opt size` does the same thing with XFS quotas under the
hood, but containerd's overlayfs snapshotter has no such option and the
request for one was closed.

### Requirements

| component | needed | why |
|---|---|---|
| containerd | 2.2.3 or newer (installer pins 2.3.8) | the mount manager has to create the block file during layer extraction; 2.2.1 fails with `could not open backing file … rwlayer.img` |
| nerdctl | 2.2.0 or newer (installer pins 2.4.3) | mount-manager support in the client |
| kernel | erofs module loaded (`modprobe erofs`, `/etc/modules-load.d/erofs.conf`) | containerd skips the snapshotter without it |
| erofs-utils | 1.7 or newer | `mkfs.erofs` for layer conversion |
| e2fsprogs | present on Ubuntu | `mkfs.ext4` for the writable block |

Ubuntu 24.04 ships containerd 2.2.1 and will not move, so the installer puts
the upstream binary in `/usr/local/bin` and points the unit at it with a
drop-in (`/etc/systemd/system/containerd.service.d/upstream.conf`). The
Ubuntu package stays for its unit, `runc` and the shim; rollback is removing
the drop-in. Restarting containerd keeps the shims and their containers
running (`KillMode=process`, `Delegate=yes`).

### Configuration

containerd (`/etc/containerd/config.toml`):

```toml
[plugins."io.containerd.snapshotter.v1.erofs"]
  default_size = "4GiB"

# so that `nerdctl pull --snapshotter erofs` can unpack; `run` does not need it
[plugins."io.containerd.transfer.v1.local"]
  [[plugins."io.containerd.transfer.v1.local".unpack_config]]
    platform = "linux/amd64"
    snapshotter = "overlayfs"
  [[plugins."io.containerd.transfer.v1.local".unpack_config]]
    platform = "linux/amd64"
    snapshotter = "erofs"
    differ = "erofs"
```

Agent (`/etc/nordkraft/config.env`): `ROOTFS_SNAPSHOTTER=erofs`. The agent
then runs `nerdctl --snapshotter erofs run …` for every new container. Unset
means containerd's default and no limit (dev nodes). Images are unpacked per
snapshotter, so the first start of each image on erofs pulls and converts its
layers once.

### Costs

- Each running container has a sparse `rwlayer.img` of `default_size`; only
  written blocks use disk. Blocks freed inside the container are not returned
  to the host until the container is removed, so a container that once wrote
  4 GiB keeps 4 GiB of host disk until its next upgrade. Plan the root disk
  for `default_size` × containers in the worst case.
- Each committed image layer keeps a leftover `rwlayer.img` from its
  extraction: the ext4 metadata of a 4 GiB file, 67 to 116 MB of real data
  per layer (measured on dellopt1; the eight layers of `nginx:alpine` cost
  about 600 MB). That is upstream behaviour in containerd 2.2.10, a cost per
  image on the node, not per container. containerd's garbage collector
  removes a container's own block file right after `rm`.
- Layer conversion to EROFS happens once per image per node.

### Containers that predate this change

Running containers stay on overlayfs until their next upgrade; the agent's
stop → rm → run moves them to erofs. Done on dellopt1 2026-11-29: containerd
2.2.10 and nerdctl 2.4.2 installed, erofs enabled, verified with a throwaway
Alpine under Kata (`df /` 3.9 GB, a 5 GB write stopped at 4 GiB, host root
disk back to its previous usage after removal), then with agent 0.3.57 and
`ROOTFS_SNAPSHOTTER=erofs`: a `nordkraft deploy nginx:alpine` landed on the
erofs snapshotter with a 3.9 GB root, and `nordkraft remove` freed the block
file within a minute. The five containers with volumes were moved the same
morning with the in-place upgrade (`PUT /api/containers/<name>/upgrade` with
the stored `volume_size`, which resends the config): each came back on erofs
with its volume quota intact and its public URL answering. Moving an image
to erofs unpacks it again, so until the overlayfs copies are pruned the node
holds both; the five moves cost about 6 GB on dellopt1's root disk. The five
containers without a volume followed the same morning with an upgrade body
that only repeats the stored image (`{"image": "<stored>"}`), about 15 s
each from the call to the service answering again.

Containers of other tenants cannot be upgraded through the tenant API, so
the controller has an admin redeploy (`POST /api/admin/containers/redeploy`,
admin key, dry run by default) that runs the same stop → rm → run with the
container's stored config, as its owner. I keep the operating recipe in my
private operations notes. Used 2026-11-29 for the three remaining containers
on dellopt1; all 13 containers on the node run on erofs since.

### Checking

```bash
# Snapshotter and mount manager loaded
ctr plugins ls | grep -E "erofs|mount-manager"

# Which containers run on erofs, and their block files
ctr -n default snapshots --snapshotter erofs ls
ls -la /var/lib/containerd/io.containerd.snapshotter.v1.erofs/snapshots/*/rwlayer.img

# From inside a container
nordkraft shell <container> -- df -h /
```

### gVisor nodes

A node that runs gVisor instead of Kata does not need any of this: runsc has
its own cap, `--overlay2=root:self,size=4g` in the shim's `runsc_config`,
which limits every sandbox's writable layer the same way.

## Placement

Quotas cap each volume and each rootfs; placement makes sure a node is never
promised more than its disks hold.

Every heartbeat from an agent carries the two filesystems that matter, total
and available in MB: the one holding the volumes (`/var/lib/nordkraft`) and
the one holding the containers' own filesystems (`/var/lib/containerd`). The
controller keeps the latest report per node in memory
(`services/node_capacity.rs`); `GET /api/nodes` shows it under `capacity`.

Before a deploy the controller walks the garage's active nodes, least loaded
first, and takes the first one with room (`services/placement.rs`):

- **Volumes** count by allocation, not by use: the sum of `volume_size_mb`
  of the containers on the node plus the new volume must stay within the
  usable part of the disk (total minus the reserve). The quota makes the
  allocation the real commitment. The disk must also actually have the
  requested amount free, in case something outside the quotas has filled it.
- **Rootfs**: the root disk must have the per-container cap
  (`NODE_ROOTFS_SIZE_MB`, 4096, the nodes' erofs `default_size`) plus the
  reserve free.
- The reserve is `NODE_DISK_RESERVE_PERCENT` of each disk, 10 by default.

When no node fits, the deploy is refused with one line per node saying why,
e.g. `dellopt1: volumes: 92160 MB already allocated + 10240 MB requested >
92160 MB usable of 102400 MB`. Growing a volume with `upgrade` goes through
the same volume check on the node that holds it.

A node that has sent no heartbeat since the controller started (or an older
agent that reports no disks) is placed on blind, with a warning in the
controller log: capacity data must never stop deploys by its absence.
Containers of the dev node (controller and agent in one process, no
heartbeat) are placed blind too.

Live since 2026-11-29 (v0.3.58): dellopt1 reports about 100 GB volumes disk
with 96 GB free and a 98 GB root disk with 43 GB free; a deploy right after
the controller restart was placed with the numbers in hand, no warning.

## Image volumes, and persistence turned on later

An image's `VOLUME` directive made nerdctl create an anonymous volume for
that path whenever the deploy did not bind-mount it: a directory under
`/var/lib/nerdctl/<ns>/volumes/default/<id>/_data` on the node's root disk,
outside both the volume quota and the rootfs cap. `rm -f` without `-v` left
it behind on every upgrade and removal; dellopt1 had 26 orphaned ones on
2026-11-29, none referenced by a container.

Since v0.3.59 the agent pulls the image before the run (`run` would have
done it itself), reads `Config.Volumes`, and gives every declared path that
no mount covers a tmpfs sized by the container's memory limit
(`--tmpfs <path>:rw,nosuid,size=<memory>`). tmpfs pages are charged to the
container's memory cgroup, so the container can never hold more than its own
limit, and the contents go with each start, like `/tmp`. The managed volume
(a bind mount) covers its own path; `/tmp` and `/var/tmp` keep their tmpfs.
Every `rm` now carries `-v`, which removes anonymous volumes only — named
volumes and bind mounts are untouched, and the platform uses neither.

`PUT /containers/<name>/upgrade` takes `enable_persistence`. Off → on: the
route defaults `volume_path` to `/data`, checks the plan quota and the node
(`room_for_growth`) for the extra volume space, and the agent — before `rm`
— copies an anonymous volume at that path, if the old container has one,
into the new managed volume with `cp -a`, so owners and modes follow. On →
off is refused: the volume holds the tenant's data. The CLI diff compares
`storage.*` too, so a changed `volume_size` alone is an upgrade; it used to
say "already up to date".

The agent's inspect reported `persistence_enabled: true` for every
container, because the `/tmp` tmpfs mounts counted; it now means "has a bind
mount".

Housekeeping on a node that ran older agents: `nerdctl volume ls` lists the
orphans, `nerdctl volume prune -f` removes every volume no container
references.

Verified 2026-11-29 on the dev node (OrbStack VM, nerdctl 2.4.2): the smoke
test's step 4c turns persistence on for a running nginx through the API,
sees the bind mount and the 256 MB size in inspect, has the data survive a
second upgrade, gets the off-switch refused, and finds `registry:3`'s
`/var/lib/registry` as a tmpfs with no anonymous volume. By hand: a
container recreated with `-v /data` (an anonymous volume holding one file)
upgraded to persistence came back with the file on the managed volume and
`nerdctl volume ls` empty.

Deployed to production 2026-11-29 16:31 UTC (dellopt1 agent, then the
controller; pg_dumpall taken first). Checked there with the 0.3.59 CLI:
inspect now reports persistence only for the five containers with a bind
mount (all ten said `true` before); a fresh nginx without persistence got a
volume through `spec-set storage.persistence true` + `diff` + `upgrade`
(bind mount at /data, 256 MB enforced), a `volume_size` change alone was a
diff and an upgrade with the data kept, turning persistence off was refused
with the container still running, `registry:3` came up with
`/var/lib/registry` as a 512 MB tmpfs and no new entry in `nerdctl volume
ls`, and removing both left the count at 26 and no managed volume dir
behind.
