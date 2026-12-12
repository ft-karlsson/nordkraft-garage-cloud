// stream — exec / PTY sessions (kubectl model: dumb relay, smart ends).
pub mod containerd_exec;
pub mod gvisor_procs;
pub mod protocol;
pub mod relay;
pub mod session;
