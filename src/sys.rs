use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const PKEXEC: &str = "/usr/bin/pkexec";
pub const HELPER: &str = "/usr/lib/kuaka/kuaka-helper";
pub const POLKIT_AGENT: &str = "/usr/lib/fiordland/polkit-agent";
pub const TAWAKI: &str = "/usr/bin/tawaki";
pub const FLATPAK: &str = "/usr/bin/flatpak";
pub const PACMAN: &str = "/usr/bin/pacman";
pub const CHECKUPDATES: &str = "/usr/bin/checkupdates";
pub const SNAPPER: &str = "/usr/bin/snapper";
pub const SYSTEMCTL: &str = "/usr/bin/systemctl";
pub const XDG_OPEN: &str = "/usr/bin/xdg-open";
pub const KUAKA: &str = "/usr/bin/kuaka";
pub const SAFE_PATH: &str = "/usr/local/bin:/usr/bin";

const OUTPUT_LIMIT: u64 = 16 << 20;
const MIN_KB: u64 = 4 * 1024 * 1024;

pub fn has(bin: &str) -> bool {
    Path::new(bin).is_file()
}

pub fn command(bin: &str) -> Command {
    let mut c = Command::new(bin);
    c.env("PATH", SAFE_PATH)
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    c
}

const STOP_GRACE: Duration = Duration::from_secs(5);
const OUTPUT_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, PartialEq, Eq)]
pub enum Run {
    Done(Option<i32>, String),
    TimedOut,
    Failed,
}

fn exited(child: &Child) -> Option<bool> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let r = unsafe {
        libc::waitid(
            libc::P_PID,
            child.id() as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if r != 0 {
        return None;
    }
    Some(unsafe { info.si_pid() } != 0)
}

fn exits_by(child: &Child, deadline: Instant) -> Option<bool> {
    loop {
        if exited(child)? {
            return Some(true);
        }
        let now = Instant::now();
        if now >= deadline {
            return Some(false);
        }
        std::thread::sleep(
            deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(50)),
        );
    }
}

fn kill_group(child: &Child, signal: libc::c_int) {
    unsafe { libc::killpg(child.id() as libc::pid_t, signal) };
}

fn stop(child: &mut Child, grace: Duration) {
    kill_group(child, libc::SIGTERM);
    let _ = exits_by(child, Instant::now() + grace);
    kill_group(child, libc::SIGKILL);
    let _ = child.wait();
}

pub fn run_output<I, S>(bin: &str, args: I, timeout: Duration) -> Run
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_command(command(bin).args(args), timeout)
}

pub fn run_command(cmd: &mut Command, timeout: Duration) -> Run {
    run_with_grace(cmd, timeout, STOP_GRACE)
}

fn run_with_grace(cmd: &mut Command, timeout: Duration, grace: Duration) -> Run {
    let Ok(mut child) = cmd
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Run::Failed;
    };
    let Some(out) = child.stdout.take() else {
        stop(&mut child, Duration::ZERO);
        return Run::Failed;
    };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.take(OUTPUT_LIMIT).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    match exits_by(&child, Instant::now() + timeout) {
        Some(true) => {}
        Some(false) => {
            stop(&mut child, grace);
            return Run::TimedOut;
        }
        None => {
            stop(&mut child, Duration::ZERO);
            return Run::Failed;
        }
    }
    let buf = rx.recv_timeout(OUTPUT_GRACE).or_else(|_| {
        kill_group(&child, libc::SIGKILL);
        rx.recv_timeout(OUTPUT_GRACE)
    });
    let status = child.wait();
    match (status, buf) {
        (Ok(status), Ok(buf)) => {
            Run::Done(status.code(), String::from_utf8_lossy(&buf).into_owned())
        }
        _ => Run::Failed,
    }
}

pub fn output<I, S>(bin: &str, args: I, timeout: Duration) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    match run_output(bin, args, timeout) {
        Run::Done(Some(0), out) => Some(out),
        _ => None,
    }
}

pub fn spawn_detached<I, S>(bin: &str, args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let child = command(bin)
        .env_remove("LC_ALL")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match child {
        Ok(mut c) => {
            std::thread::spawn(move || {
                let _ = c.wait();
            });
            true
        }
        Err(_) => false,
    }
}

pub fn read_limited(path: &Path, limit: u64) -> Option<String> {
    let f = std::fs::File::open(path).ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    f.take(limit).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

pub fn clean_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for n in chars.by_ref() {
                    if ('@'..='~').contains(&n) {
                        break;
                    }
                }
            }
            continue;
        }
        if c == '\t' {
            out.push(' ');
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

pub fn https_url(url: &str) -> bool {
    url.starts_with("https://")
        && url.len() < 2048
        && !url
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '"' || c == '\\')
}

pub fn valid_pkg_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@._+-".contains(&b))
}

pub fn valid_version(v: &str) -> bool {
    v.len() <= 128
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-:~".contains(&b))
}

pub fn flag(name: &str) -> Option<bool> {
    match std::env::var(name).ok()?.as_str() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

pub fn mem_total_kb(meminfo: &str) -> Option<u64> {
    meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse().ok())
}

pub fn software_gl(get: impl Fn(&str) -> Option<String>) -> bool {
    if get("LIBGL_ALWAYS_SOFTWARE").is_some_and(|v| !v.is_empty() && v != "0") {
        return true;
    }
    if get("GALLIUM_DRIVER").is_some_and(|v| v == "llvmpipe" || v == "softpipe") {
        return true;
    }
    get("SLINT_BACKEND").is_some_and(|v| v.contains("software"))
}

fn render_node() -> bool {
    std::fs::read_dir("/dev/dri")
        .map(|d| {
            d.flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("renderD"))
        })
        .unwrap_or(false)
}

pub fn low_end() -> bool {
    if let Some(forced) = flag("KUAKA_LOW_END") {
        return forced;
    }
    if software_gl(|k| std::env::var(k).ok()) {
        return true;
    }
    let mem = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| mem_total_kb(&m));
    if mem.is_some_and(|kb| kb < MIN_KB) {
        return true;
    }
    !render_node()
}

pub fn reduce_motion(low: bool) -> bool {
    flag("KUAKA_REDUCE_MOTION").unwrap_or(low)
}

fn font_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/usr/share/fonts"),
        PathBuf::from("/usr/local/share/fonts"),
    ];
    if let Some(data) = data_home() {
        dirs.push(data.join("fonts"));
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        dirs.push(home.join(".fonts"));
    }
    dirs
}

pub fn symbols_font() -> bool {
    if let Some(forced) = flag("KUAKA_SYMBOLS") {
        return forced;
    }
    let is_symbols = |p: &Path| {
        p.file_name()
            .map(|n| n.to_string_lossy().starts_with("MaterialSymbolsRounded"))
            .unwrap_or(false)
    };
    for dir in font_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if is_symbols(&p) {
                return true;
            }
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                if let Ok(sub) = std::fs::read_dir(&p) {
                    if sub.flatten().any(|s| is_symbols(&s.path())) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

pub fn theme_mode() -> i32 {
    match std::env::var("KUAKA_THEME").as_deref() {
        Ok("dark") => 1,
        Ok("light") => 2,
        _ => 0,
    }
}

fn xdg_dir(var: &str, fallback: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|h| h.join(fallback))
        })
}

pub fn config_home() -> Option<PathBuf> {
    xdg_dir("XDG_CONFIG_HOME", ".config")
}

pub fn state_home() -> Option<PathBuf> {
    xdg_dir("XDG_STATE_HOME", ".local/state")
}

pub fn data_home() -> Option<PathBuf> {
    xdg_dir("XDG_DATA_HOME", ".local/share")
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn boot_time(stat: &str) -> Option<i64> {
    stat.lines()
        .find_map(|l| l.strip_prefix("btime "))
        .and_then(|v| v.trim().parse().ok())
}

pub fn on_battery() -> bool {
    let Ok(entries) = std::fs::read_dir("/sys/class/power_supply") else {
        return false;
    };
    let mut battery = false;
    for e in entries.flatten() {
        let p = e.path();
        let read = |f: &str| {
            std::fs::read_to_string(p.join(f))
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        match read("type").as_str() {
            "Mains" | "USB" if read("online") == "1" => return false,
            "Battery" if read("scope") != "Device" => battery = true,
            _ => {}
        }
    }
    battery
}

pub fn metered() -> bool {
    let check = || -> zbus::Result<u32> {
        let conn = zbus::blocking::Connection::system()?;
        let proxy = zbus::blocking::Proxy::new(
            &conn,
            "org.freedesktop.NetworkManager",
            "/org/freedesktop/NetworkManager",
            "org.freedesktop.NetworkManager",
        )?;
        proxy.get_property::<u32>("Metered")
    };
    matches!(check(), Ok(1) | Ok(3))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo() {
        assert_eq!(
            mem_total_kb("MemTotal:        3906848 kB\nMemFree: 1 kB"),
            Some(3906848)
        );
        assert_eq!(mem_total_kb("nothing"), None);
    }

    #[test]
    fn software() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert!(software_gl(env(&[("LIBGL_ALWAYS_SOFTWARE", "1")])));
        assert!(!software_gl(env(&[("LIBGL_ALWAYS_SOFTWARE", "0")])));
        assert!(software_gl(env(&[("GALLIUM_DRIVER", "llvmpipe")])));
        assert!(software_gl(env(&[("SLINT_BACKEND", "winit-software")])));
        assert!(!software_gl(env(&[])));
    }

    #[test]
    fn names() {
        assert!(valid_pkg_name("linux-firmware"));
        assert!(valid_pkg_name("lib32-mesa"));
        assert!(valid_pkg_name("org.mozilla.firefox"));
        assert!(!valid_pkg_name("-Syu"));
        assert!(!valid_pkg_name("a b"));
        assert!(!valid_pkg_name("a;rm"));
        assert!(!valid_pkg_name(""));
        assert!(valid_version("1:2.3.4-1"));
        assert!(!valid_version("1 2"));
    }

    #[test]
    fn urls() {
        assert!(https_url("https://archlinux.org/news/x/"));
        assert!(!https_url("http://example.com"));
        assert!(!https_url("--help"));
        assert!(!https_url("https://a b"));
        assert!(!https_url("file:///etc/passwd"));
    }

    #[test]
    fn update_check_times_out_and_preserves_no_updates_status() {
        assert_eq!(
            run_output(
                "/bin/sh",
                ["-c", "sleep 5 & wait"],
                Duration::from_millis(50)
            ),
            Run::TimedOut
        );
        assert_eq!(
            run_output("/bin/sh", ["-c", "exit 2"], Duration::from_secs(2)),
            Run::Done(Some(2), String::new())
        );
        assert_eq!(
            run_output("/bin/sh", ["-c", "echo ok"], Duration::from_secs(2)),
            Run::Done(Some(0), "ok\n".into())
        );
        assert_eq!(
            run_output("/nonexistent/kuaka-test", ["x"], Duration::from_secs(1)),
            Run::Failed
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kuaka-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn gone(pid: &str) -> bool {
        let stat = format!("/proc/{}/stat", pid.trim());
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            match std::fs::read_to_string(&stat) {
                Err(_) => return true,
                Ok(s)
                    if s.rsplit(')')
                        .next()
                        .is_some_and(|r| r.trim_start().starts_with('Z')) =>
                {
                    return true
                }
                Ok(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        false
    }

    #[test]
    fn timed_out_check_cleans_its_own_lock() {
        let d = scratch("lock");
        let lock = d.join("db.lck");
        let script = d.join("checkupdates");
        std::fs::write(
            &script,
            "trap 'rm -f \"$LOCK\"' INT TERM EXIT\n: > \"$LOCK\"\nsleep 30\n",
        )
        .unwrap();
        let mut c = command("/bin/bash");
        c.arg(&script).env("LOCK", &lock);
        let start = Instant::now();
        assert_eq!(
            run_with_grace(&mut c, Duration::from_millis(300), Duration::from_secs(5)),
            Run::TimedOut
        );
        assert!(start.elapsed() < Duration::from_secs(4));
        assert!(!lock.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn stubborn_check_is_killed_after_the_grace() {
        let d = scratch("stubborn");
        let pid = d.join("pid");
        let mut c = command("/bin/bash");
        c.args(["-c", "trap '' TERM; echo $$ > \"$P\"; sleep 30"])
            .env("P", &pid);
        let start = Instant::now();
        assert_eq!(
            run_with_grace(
                &mut c,
                Duration::from_millis(200),
                Duration::from_millis(300)
            ),
            Run::TimedOut
        );
        assert!(start.elapsed() < Duration::from_secs(3));
        assert!(gone(&std::fs::read_to_string(&pid).unwrap()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn real_checkupdates_timeout_leaves_no_stale_lock() {
        if !has(CHECKUPDATES) || !has("/usr/bin/fakeroot") {
            eprintln!("checkupdates or fakeroot missing, skipping");
            return;
        }
        let d = scratch("checkupdates");
        let bin = d.join("bin");
        let db = d.join("db");
        let started = d.join("started");
        std::fs::create_dir_all(&bin).unwrap();
        let shim = bin.join("pacman");
        std::fs::write(
            &shim,
            format!(
                "#!/bin/bash\nif [ \"$1\" != -Sy ]; then exec /usr/bin/pacman \"$@\"; fi\nwhile [ $# -gt 0 ]; do [ \"$1\" = --dbpath ] && db=$2; shift; done\n: > \"$db/db.lck\"\n: > {}\nsleep 30\n",
                started.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let mut c = command(CHECKUPDATES);
        c.arg("--nocolor")
            .env("CHECKUPDATES_DB", &db)
            .env("PATH", format!("{}:{SAFE_PATH}", bin.display()));
        assert_eq!(
            run_with_grace(&mut c, Duration::from_secs(3), STOP_GRACE),
            Run::TimedOut
        );
        assert!(started.exists(), "the fake download never started");
        assert!(std::fs::symlink_metadata(db.join("db.lck")).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn leftover_child_holding_output_is_killed() {
        let start = Instant::now();
        let Run::Done(code, out) = run_output(
            "/bin/sh",
            ["-c", "sleep 30 & echo $!; exit 0"],
            Duration::from_secs(10),
        ) else {
            panic!("check did not finish");
        };
        assert_eq!(code, Some(0));
        assert!(start.elapsed() < Duration::from_secs(8));
        assert!(gone(&out));
    }

    #[test]
    fn cleans() {
        assert_eq!(clean_line("\u{1b}[1;32mok\u{1b}[0m\tdone\r"), "ok done");
    }

    #[test]
    fn boot() {
        assert_eq!(boot_time("cpu 1 2\nbtime 1795435200\n"), Some(1795435200));
    }
}
