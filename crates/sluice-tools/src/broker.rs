//! Isolated broker for stdio MCP servers.
//!
//! The gateway starts `<exe> tool-broker` with an empty environment. The first
//! stdin line is a `Spec`; everything after is relayed to the tool, which runs
//! inside bubblewrap (when enabled) with resource limits applied by a small
//! `tool-exec` stage. Closing the broker's stdin kills the whole tool tree.

use serde::{Deserialize, Serialize};
use sluice_config::Sandbox;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};

#[derive(Debug, Serialize, Deserialize)]
pub struct Spec {
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub sandbox: Sandbox,
    pub max_line: usize,
}

#[derive(Debug, Serialize, Deserialize)]
struct Limits {
    cpu_seconds: u64,
    memory_mb: u64,
    max_processes: Option<u64>,
    max_file_mb: u64,
}

const INNER_EXE: &str = "/run/sluice-broker";

fn bwrap_args(s: &Spec, exe: &str) -> Vec<String> {
    let mut a: Vec<String> =
        ["--die-with-parent", "--new-session", "--unshare-all", "--clearenv", "--cap-drop", "ALL"].map(String::from).to_vec();
    let mut add = |v: &[&str]| a.extend(v.iter().map(|s| s.to_string()));
    if s.sandbox.network {
        add(&["--share-net", "--ro-bind-try", "/etc/resolv.conf", "/etc/resolv.conf", "--ro-bind-try", "/etc/hosts", "/etc/hosts"]);
    }
    add(&["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--tmpfs", "/run"]);
    add(&["--ro-bind", "/usr", "/usr", "--ro-bind-try", "/etc/ssl", "/etc/ssl", "--ro-bind-try", "/etc/alternatives", "/etc/alternatives"]);
    for d in ["/bin", "/sbin", "/lib", "/lib64"] {
        match std::fs::read_link(d) {
            Ok(t) => add(&["--symlink", &t.to_string_lossy(), d]),
            Err(_) => add(&["--ro-bind-try", d, d]),
        }
    }
    for p in &s.sandbox.read_only_paths {
        add(&["--ro-bind", p, p]);
    }
    for p in &s.sandbox.writable_paths {
        add(&["--bind", p, p]);
    }
    add(&["--ro-bind", exe, INNER_EXE]);
    add(&["--chdir", s.sandbox.working_dir.as_deref().unwrap_or("/tmp")]);
    for (k, v) in &s.env {
        add(&["--setenv", k, v]);
    }
    a
}

/// Entry point of the `tool-broker` process. Returns its exit code.
pub fn run_broker() -> i32 {
    let mut stdin = BufReader::new(std::io::stdin());
    let mut first = String::new();
    if stdin.by_ref().take(1 << 20).read_line(&mut first).is_err() {
        return 2;
    }
    let spec: Spec = match serde_json::from_str(&first) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("tool-broker: invalid spec: {e}");
            return 2;
        }
    };
    let Ok(exe) = std::env::current_exe() else { return 2 };
    let exe = exe.to_string_lossy().into_owned();
    let b = &spec.sandbox;
    let limits = Limits {
        cpu_seconds: b.cpu_seconds,
        memory_mb: b.memory_mb,
        // The limit counts every process of the user, so it is only meaningful
        // inside the sandbox's own user namespace.
        max_processes: b.isolate.then_some(b.max_processes),
        max_file_mb: b.max_file_mb,
    };
    let limits = serde_json::to_string(&limits).unwrap_or_default();
    let mut cmd = if b.isolate {
        let mut c = Command::new("bwrap");
        c.args(bwrap_args(&spec, &exe)).args(["--", INNER_EXE]);
        c
    } else {
        let mut c = Command::new(&exe);
        if let Some(d) = &b.working_dir {
            c.current_dir(d);
        }
        c
    };
    cmd.args(["tool-exec", &limits, "--"]).args(&spec.command);
    let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
    cmd.env_clear().env("PATH", path);
    if !b.isolate {
        cmd.envs(&spec.env);
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = match cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("tool-broker: cannot start sandbox: {e}");
            return 3;
        }
    };
    let pid = child.id();
    let (Some(mut to), Some(from)) = (child.stdin.take(), child.stdout.take()) else { return 3 };
    std::thread::spawn(move || {
        let mut line = Vec::new();
        while matches!(stdin.read_until(b'\n', &mut line), Ok(n) if n > 0) {
            if to.write_all(&line).and_then(|()| to.flush()).is_err() {
                break;
            }
            line.clear();
        }
        // Gateway closed the pipe or died: tear the tool down.
        kill_group(pid);
    });
    let mut from = BufReader::new(from);
    let mut out = std::io::stdout().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        match from.by_ref().take(spec.max_line as u64 + 1).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(n) if n > spec.max_line => {
                eprintln!("tool-broker: tool output line exceeds {} bytes", spec.max_line);
                break;
            }
            Ok(_) => {
                if out.write_all(&line).and_then(|()| out.flush()).is_err() {
                    break;
                }
            }
        }
    }
    kill_group(pid);
    child.wait().ok().and_then(|s| s.code()).unwrap_or(1)
}

#[cfg(unix)]
fn kill_group(pid: u32) {
    // SAFETY: plain syscall; the negative pid addresses the group created above.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}
#[cfg(not(unix))]
fn kill_group(_pid: u32) {
    std::process::exit(1);
}

/// Entry point of `tool-exec <limits> -- <command...>`: applies limits, then
/// becomes the tool. Only returns on failure.
pub fn run_exec(args: &[String]) -> i32 {
    let [limits, sep, command @ ..] = args else { return 2 };
    let (Ok(l), true, [prog, rest @ ..]) = (serde_json::from_str::<Limits>(limits), sep == "--", command) else { return 2 };
    #[cfg(unix)]
    {
        #[cfg(target_os = "linux")]
        type Res = libc::__rlimit_resource_t;
        #[cfg(not(target_os = "linux"))]
        type Res = libc::c_int;
        let set = |r: Res, v: u64| {
            let lim = libc::rlimit { rlim_cur: v as libc::rlim_t, rlim_max: v as libc::rlim_t };
            // SAFETY: `lim` is a valid rlimit for the duration of the call.
            unsafe { libc::setrlimit(r, &lim) == 0 }
        };
        let ok = set(libc::RLIMIT_CPU, l.cpu_seconds)
            && set(libc::RLIMIT_AS, l.memory_mb << 20)
            && set(libc::RLIMIT_FSIZE, l.max_file_mb << 20)
            && set(libc::RLIMIT_NOFILE, 256)
            && set(libc::RLIMIT_CORE, 0)
            && l.max_processes.is_none_or(|n| set(libc::RLIMIT_NPROC, n));
        if !ok {
            eprintln!("tool-exec: cannot apply resource limits");
            return 4;
        }
        let e = std::os::unix::process::CommandExt::exec(Command::new(prog).args(rest));
        eprintln!("tool-exec: {prog}: {e}");
        127
    }
    #[cfg(not(unix))]
    {
        let _ = l;
        Command::new(prog).args(rest).status().ok().and_then(|s| s.code()).unwrap_or(127)
    }
}
