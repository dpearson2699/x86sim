//! Boots and stops a phone (`x86sim ctl boot`; the launcher, hub, MCP and pool start it through crate::instance).
//!
//! A boot runs every process of the phone under libarm64jit in a Darling prefix of its own (A64_DPREFIX, default
//! $X86SIM_SCRATCH/a64prefix<sfx>: only that container is shut down and restarted), with its device dir (A64_DEVICE),
//! state dir (A64_STATE, default var/run-a64<sfx>) and frame ring. It is one process, named `x86sim-boot`, that
//!   1. gates on the host limits (crate::limits; a slot claimed for this device, owned by this process),
//!   2. starts the GPU helper (mtlvk.rs) and writes the device (jobs.rs -> crate::mksimdevice) and prefix (prep.rs),
//!   3. stops the device's last container (container.rs) and starts its host services (`x86sim ctl simaudio`,
//!      `jetsam`, `mdnsresponder`, `fmrelay`: crate::services),
//!   4. starts the container in a systemd scope with IO / CPU / memory caps (`x86sim ctl boot inner`),
//!   5. with A64_KEEP=1, waits for the container to start the phone's launchd_sim: a container that does not (Darling
//!      gave up waiting for its shellspawn, or nothing within A64_LAUNCH_WAIT s, default 300) is stopped with its
//!      scope, <state>/boot-failed says why, and the boot ends (exit 1),
//!   6. keeps watching the phone: its GPU helper, the AOT image check, the page-cache records, the boot watchdog
//!      (crate::bootwatch). SECS (default 90) seconds in, it prints a summary; without A64_KEEP=1 it then stops the
//!      phone, else it lives on until its watches end (the GPU helper's: with the container).
//!
//! The boot outlives whoever started it (the launcher spawns it with setsid); a stop or a new boot of the device ends
//! it. The container's processes never are its children (proc::spawn_detached).
//!
//! Its knobs are environment variables (as the launcher and the scripts pass them): A64_KEEP, SECS, A64_JOBS
//! (min|slim|std|full), X86SIM_METAL (0|1|backboardd|all, default all), MTLVK_DEVICE_ID / MTLVK_DEVICE, A64_MTLVK_SOCKET
//! (share a running helper), A64_MTLVK_WAIT (a paired partner's state dir: wait for its helper), A64_ENV (extra K=V for
//! launchd_sim), A64_RUNTIME, A64_DROP, A64_PARK, A64_SLIM, A64_KEEP_WIDGETS, A64_CLONE_FROM, A64_GATE_ONLY,
//! X86SIM_LIMITS(_WAIT), A64_LAUNCH_WAIT, A64_PREFETCH, A64_BOOTWATCH, A64_MTLVK_WATCH, A64_PREFIX_HEAL, A64_HOST_DAEMONS, X86SIM_MDNS,
//! X86SIM_JETSAM, X86SIM_AUDIO, X86SIM_OS_LOG, X86SIM_FM_RELAY, X86SIM_HID (auto|apple|own|0), X86SIM_BRIDGE (auto|apple|own|standin|0), X86SIM_AOT_AUTOUPDATE. Everything else comes
//! from cli/lib/config.sh (environment > x86sim.env > limits.env > defaults) and goes to the container's environment.
pub mod container;
pub mod jobs;
pub mod mtlvk;
pub mod prep;
pub mod proc;

use crate::exit::fail;
use anyhow::{Context, Result};
use proc::{same_path, spawn_detached, Proc};
use std::collections::{BTreeMap, HashMap};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use tracing::{debug, info, warn};

/// The process name of a boot (comm), as the launcher, erase / clone and the GPU helpers' stops find it
pub const COMM: &str = "x86sim-boot";
const DV: &str = "/Volumes/SystemRoot";

/// A boot running on this host and its device (A64_DEVICE: a boot re-execs itself with it, resolved)
pub struct BootProc {
    pub pid: u32,
    pub device: PathBuf,
}

pub fn boots() -> Vec<BootProc> {
    Proc::all().filter(|p| p.comm() == COMM).filter_map(|p| Some(BootProc { device: PathBuf::from(p.var("A64_DEVICE")?), pid: p.0 })).collect()
}

/// A boot of `dev` runs (starting, or watching its phone)
pub fn booting(dev: &Path) -> bool {
    boots().iter().any(|b| same_path(&b.device, dev))
}

/// <state>/boot-failed: a boot whose container never started the phone writes its time and why, then ends
fn failure_file(st: &Path) -> PathBuf {
    st.join("boot-failed")
}

/// Why the last boot of the state dir `st` failed, when it did at or after `since` (unix seconds)
pub fn failure(st: &Path, since: f64) -> Option<String> {
    let t = std::fs::read_to_string(failure_file(st)).ok()?;
    let (at, why) = t.split_once('\n')?;
    (at.trim().parse::<f64>().ok()? >= since).then(|| why.trim().to_string()).filter(|w| !w.is_empty())
}

/// What the container's launcher said last (lsim.out: Darling's own messages, such as "Timed out waiting for
/// shellspawn in container"), its last few lines
fn launcher_said(st: &Path) -> String {
    let t = std::fs::read_to_string(st.join("lsim.out")).unwrap_or_default();
    let lines: Vec<&str> = t.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    lines[lines.len().saturating_sub(3)..].join(" / ")
}

/// The container's launcher (`darling shell` under `timeout`) has started the phone's launchd_sim: Ok. It is gone with
/// none started, or none appeared within `first_s`, or the phone is not up within `limit_s`: Err (why). Darling's
/// launcher gives up a minute in when the container's shellspawn never comes up ("Timed out waiting for shellspawn
/// in container", a prefix whose first setup was cut short: #293); its container stayed up, and this boot watched a
/// phone at "starting" for good.
fn await_launch(up: &dyn Fn() -> bool, launcher: &dyn Fn() -> bool, first_s: f64, limit_s: f64, poll: Duration) -> std::result::Result<(), String> {
    let t0 = std::time::Instant::now();
    let mut seen = false;
    loop {
        if up() {
            return Ok(());
        }
        let l = launcher();
        seen |= l;
        let waited = t0.elapsed().as_secs_f64();
        let why = if seen && !l {
            Some("the container's launcher ended without starting the phone".to_string())
        } else if !seen && waited >= first_s {
            Some(format!("no container launcher after {first_s:.0} s"))
        } else if waited >= limit_s {
            Some(format!("the phone did not start within {limit_s:.0} s"))
        } else {
            None
        };
        if let Some(why) = why {
            // launchd_sim may have come up as the launcher handed over
            std::thread::sleep(poll);
            return if up() { Ok(()) } else { Err(why) };
        }
        std::thread::sleep(poll);
    }
}

/// cli/lib/config.sh's settings: `all` as the shell sees them (x86sim.env's plain assignments too), `env` what it
/// exports (the environment of the boot's programs and of the container)
struct Cfg {
    all: HashMap<String, String>,
    env: BTreeMap<String, String>,
}

impl Cfg {
    fn load(pre: &[(String, String)]) -> Result<Cfg> {
        let c = crate::config::source(None, pre)?;
        Ok(Cfg { all: c.all, env: c.env.into_iter().collect() })
    }

    /// A setting ("" when unset)
    fn var(&self, k: &str) -> String {
        self.all.get(k).cloned().unwrap_or_default()
    }

    fn is_set(&self, k: &str) -> bool {
        self.all.contains_key(k)
    }

    /// A setting, or `default` when unset or empty (sh's ${K:-default})
    fn or(&self, k: &str, default: &str) -> String {
        Some(self.var(k)).filter(|v| !v.is_empty()).unwrap_or_else(|| default.into())
    }

    /// Exports `k` to every program the boot starts from here on
    fn set(&mut self, k: &str, v: impl Into<String>) {
        let v = v.into();
        self.all.insert(k.into(), v.clone());
        self.env.insert(k.into(), v);
    }

    fn cmd(&self, prog: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut c = Command::new(prog);
        c.env_clear().envs(&self.env).stdin(Stdio::null());
        c
    }

    fn pairs(&self) -> Vec<(String, String)> {
        self.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }
}

/// The phone's dirs: device, state dir, Darling prefix, as the launcher names them (instance.rs: device-a64<sfx> ->
/// var/run-a64<sfx>, a64prefix<sfx>; another dir name <n>: -<n>). These defaulted to device-a64's, so a script booting
/// another device by A64_DEVICE alone wrote into the user's phone (2026-11-19). The state dir is resolved: a worktree
/// reaches var/ through a link, and the GPU helper's socket in it got longer than a Darwin socket path (104 bytes with
/// /Volumes/SystemRoot in front): metalhostd's connect was cut short and no process had a Metal device.
struct Dirs {
    root: PathBuf,
    dev: PathBuf,
    st: PathBuf,
    prefix: PathBuf,
}

fn sfx(dev: &Path) -> String {
    let name = dev.file_name().unwrap_or_default().to_string_lossy().into_owned();
    name.strip_prefix("device-a64").map(str::to_string).unwrap_or_else(|| format!("-{name}"))
}

fn state_of(root: &Path, dev: &Path) -> PathBuf {
    proc::realpath(&std::env::var_os("A64_STATE").map(PathBuf::from).unwrap_or_else(|| root.join(format!("var/run-a64{}", sfx(dev)))))
}

fn dirs(root: &Path, dev: &Path, cfg: &Cfg) -> Dirs {
    let prefix = std::env::var_os("A64_DPREFIX").map(PathBuf::from).unwrap_or_else(|| Path::new(&cfg.var("X86SIM_SCRATCH")).join(format!("a64prefix{}", sfx(dev))));
    Dirs { root: root.into(), dev: dev.into(), st: state_of(root, dev), prefix }
}

fn device_of_env(root: &Path) -> PathBuf {
    proc::realpath(&std::env::var_os("A64_DEVICE").map(PathBuf::from).unwrap_or_else(|| root.join("var/device-a64")))
}

/// Soft open-files limit to the hard one (at most 65536): Darling keeps each thread's darlingserver socket at the top
/// of the soft limit and other descriptors at 1000 and up, so with 1024 a process with a few dozen threads ran out
/// (launchd_sim aborted). darlingserver passes it on to every phone process. A hard limit of 1024 can't be helped here:
/// launchd_sim aborts ~1 s into the boot.
fn raise_nofile() {
    let mut r = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: plain libc calls on a local struct
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) != 0 {
            return;
        }
        let want = r.rlim_max.min(65536);
        if r.rlim_cur < want {
            r.rlim_cur = want;
            libc::setrlimit(libc::RLIMIT_NOFILE, &r);
        }
    }
    if r.rlim_max <= 1024 {
        warn!("the open files limit is {} (hard): phones abort at 1024 (raise it: ulimit -Hn / LimitNOFILE)", r.rlim_max);
    }
}

fn sim_env(dev: &Path) -> Vec<String> {
    std::fs::read_to_string(dev.join("sim.env")).unwrap_or_default().lines().map(str::to_string).collect()
}

fn sim_var(lines: &[String], k: &str) -> String {
    lines.iter().find_map(|l| l.strip_prefix(k)?.strip_prefix('=')).unwrap_or("").to_string()
}

/// A host service of the boot (`x86sim ctl <args>`), in a session of its own, its pid in <state>/<name>.pid
fn service(cfg: &Cfg, st: &Path, name: &str, args: &[&std::ffi::OsStr], extra: &[(&str, &str)]) {
    let Some((out, err)) = std::fs::File::create(st.join(format!("{name}.log"))).ok().and_then(|l| Some((l.try_clone().ok()?, l))) else { return };
    let mut c = cfg.cmd(crate::aot::bin());
    c.arg("ctl").args(args).envs(extra.iter().copied()).stdout(out).stderr(err);
    if let Ok(pid) = spawn_detached(&mut c, true, false) {
        debug!(pid, "started {name}");
        let pidname = if name == "mdnsresponder" { "mdns" } else { name };
        let _ = std::fs::write(st.join(format!("{pidname}.pid")), format!("{pid}\n"));
    }
}

/// Ends the boot's host services (jetsam, mDNS, simaudio, the FoundationModels relay), also an mDNS server whose
/// pidfile a later boot overwrote (two from the day before still served var/run-a64)
fn stop_services(st: &Path) {
    for (pid, sock) in [("jetsam", None), ("mdns", Some("mDNSResponder")), ("simaudio", Some("simaudio-tap.sock")), ("fmrelay", None)] {
        proc::end_pidfile(&st.join(format!("{pid}.pid")), "x86sim-ctl");
        if let Some(s) = sock {
            let _ = std::fs::remove_file(st.join(s));
        }
    }
    let mine = st.join("mDNSResponder");
    for p in Proc::all().filter(|p| p.comm() == "x86sim-ctl") {
        let a = p.argv();
        if let [_, _, tool, sock] = a.as_slice() {
            if tool == "mdnsresponder" && same_path(Path::new(sock), &mine) {
                proc::kill(p.0, libc::SIGTERM);
            }
        }
    }
}

/// Stops a phone: its container, its host services, and (unless `keep_mtlvk`, the launcher's restart) every GPU
/// helper its state dir started that no other phone uses. Its frame rings go (RAM 15: /run/user is RAM; a stopped
/// phone's stayed resident until its next boot), and a long-path simhid socket's target.
pub fn stop(dev: &Path, st: &Path, prefix: &Path, keep_mtlvk: bool) -> Result<()> {
    let root = crate::aot::repo_root();
    let cfg = Cfg::load(&[])?;
    let darling = PathBuf::from(cfg.or("X86SIM_PREFIX", &root.join("darling-prefix").to_string_lossy())).join("bin/darling");
    let (dev, st) = (proc::realpath(dev), proc::realpath(st));
    crate::oom::stopped(&st);
    container::stop(&darling, &dev, &st, prefix);
    stop_services(&st);
    if !keep_mtlvk {
        mtlvk::stop_all(&st, Some(prefix));
    }
    let ring = sim_var(&sim_env(&dev), "SIMFB_RING");
    if let Some(r) = ring.strip_prefix(DV).filter(|r| !r.is_empty()) {
        let _ = std::fs::remove_file(r);
        let base = r.strip_suffix(".ring").unwrap_or(r);
        (0..10).for_each(|i| drop(std::fs::remove_file(format!("{base}-{i}.ring"))));
    }
    let hid = dev.join("data/simhid.sock");
    if let Ok(t) = std::fs::read_link(&hid) {
        let _ = std::fs::remove_file(t);
        let _ = std::fs::remove_file(hid);
    }
    Ok(())
}

/// `x86sim ctl boot --stop`: stops A64_DEVICE (A64_STATE, A64_DPREFIX as for a boot)
pub fn stop_cli() -> Result<i32> {
    let root = crate::aot::repo_root();
    let dev = device_of_env(&root);
    let d = dirs(&root, &dev, &Cfg::load(&[])?);
    stop(&d.dev, &d.st, &d.prefix, std::env::var("A64_KEEP_MTLVK").as_deref() == Ok("1"))?;
    Ok(0)
}

/// `x86sim ctl boot [JOB...]`: boots A64_DEVICE (extra JOBs: mksimdevice's job specs). Exit 3 at a host limit, 1 when
/// the device can't boot.
pub fn start(extra: &[String]) -> Result<i32> {
    let root = crate::aot::repo_root();
    let dev = device_of_env(&root);
    // the device resolved in the environment and the boot's name, for every check that looks for a boot of a device
    if std::env::var_os("A64_DEVICE").as_deref() != Some(dev.as_os_str()) {
        return Err(crate::aot::tool("ctl").arg("boot").args(extra).env("A64_DEVICE", &dev).exec().into());
    }
    // SAFETY: plain libc call with a NUL-terminated name
    unsafe { libc::prctl(libc::PR_SET_NAME, c"x86sim-boot".as_ptr()) };
    raise_nofile();
    if !crate::sim::is_device(&dev) {
        return Err(crate::sim::no_device(&dev));
    }
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    // erase / clone (crate::devlife::Lifecycle) hold <phone>/.lifecycle.lock while they work: no boot of a phone being
    // erased. Checked after this process exists with A64_DEVICE, as they look for it after taking the lock.
    if dev.is_dir() {
        let f = std::fs::File::options().create(true).append(true).open(dev.join(".lifecycle.lock"))?;
        // SAFETY: plain flock on an open file
        if unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&f), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(fail(1, format!("x86sim boot: {} is being erased or cloned", dev.display())));
        }
    }
    // Speed 24: a device's iOS version is its <device>/runtime (a runtimes/ dir name); A64_RUNTIME overrides. A device
    // whose runtime refuses its model is "unavailable" in CoreSimulator, which won't boot it.
    let runtime = match std::env::var_os("A64_RUNTIME") {
        Some(r) => PathBuf::from(r),
        None => {
            if let Some(why) = crate::sim::device_unavailable(&dev) {
                return Err(fail(1, format!("{} is unavailable: {why}", dev.file_name().unwrap_or_default().to_string_lossy())));
            }
            let rt = std::fs::read_to_string(dev.join("runtime")).map(|s| s.trim().to_string()).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "ios-27.2-24B8117-arm64".into());
            root.join("runtimes").join(rt).join("RuntimeRoot")
        }
    };
    // the host limits for every boot, whoever starts it: a slot claimed for this device under a host-wide lock (two
    // boots racing for the last slot: one gets it), held by this process. One the launcher / MCP / pool let through
    // already is found and taken over. X86SIM_LIMITS_WAIT=S waits up to S s for room; A64_GATE_ONLY=1: only this check.
    let devs = dev.display().to_string();
    if env("X86SIM_LIMITS") != "0" {
        let wait = env("X86SIM_LIMITS_WAIT").parse().unwrap_or(0.0);
        let why = crate::limits::gate_wait(std::slice::from_ref(&devs), std::process::id() as i64, 0.0, wait, &crate::queue::Who::me("boot"), Some(&|m: &str| info!("{m}")))?;
        if !why.is_empty() {
            return Err(fail(crate::limits::EXIT_LIMIT, format!("x86sim: not booting {}: {}", dev.file_name().unwrap_or_default().to_string_lossy(), why.join("; "))));
        }
    }
    if env("A64_GATE_ONLY") == "1" {
        return Ok(0);
    }
    let rtname = runtime.parent().and_then(Path::file_name).unwrap_or_default().to_string_lossy().into_owned();
    let (platform, build) = match crate::sim::parse_runtime_dir(&rtname) {
        Some((p, _, b)) => (p, b),
        None => {
            let v = crate::mksimdevice::read_dict(&runtime.join("System/Library/CoreServices/SystemVersion.plist"));
            let name = v.as_ref().and_then(|d| d.get("ProductName")?.as_string().map(str::to_string)).unwrap_or_default();
            (
                match name.as_str() {
                    "Apple TVOS" => "tvos",
                    "Watch OS" => "watchos",
                    "xrOS" | "visionOS" => "xros",
                    _ => "ios",
                },
                String::new(),
            )
        }
    };
    let hostdir = if platform == "ios" { "arm64".to_string() } else { format!("arm64-{platform}") };
    let mut pre = crate::limits::device_vars(&dev);
    for (k, v) in [
        ("X86SIM_ARCH", "arm64"),
        ("A64_DEVICE", &*devs),
        ("X86SIM_DEVICE", &devs),
        ("X86SIM_RUNTIME", &runtime.to_string_lossy()),
        ("A64_PLATFORM", platform),
        ("X86SIM_STATE", &state_of(&root, &dev).to_string_lossy()),
    ] {
        pre.push((k.into(), v.into()));
    }
    let cfg = Cfg::load(&pre)?;
    let d = dirs(&root, &dev, &cfg);
    debug!(runtime = %runtime.display(), state = %d.st.display(), prefix = %d.prefix.display(), "booting {}", dev.display());
    Boot { cfg, d, runtime, platform, build, hostdir, secs: env("SECS").parse().unwrap_or(90), keep: env("A64_KEEP") == "1" }.run(extra)
}

struct Boot {
    cfg: Cfg,
    d: Dirs,
    runtime: PathBuf,
    platform: &'static str,
    build: String,
    hostdir: String,
    secs: u64,
    keep: bool,
}

impl Boot {
    fn metal(&self) -> bool {
        !matches!(self.cfg.var("X86SIM_METAL").as_str(), "" | "0")
    }

    fn run(mut self, extra: &[String]) -> Result<i32> {
        let Dirs { root, dev, st, .. } = &self.d;
        let (root, dev, st) = (root.clone(), dev.clone(), st.clone());
        let scratch = PathBuf::from(self.cfg.var("X86SIM_SCRATCH"));
        let jc = match self.cfg.var("X86SIM_A64_JITCACHE_DIR") {
            j if !j.is_empty() => PathBuf::from(j),
            _ if !self.build.is_empty() && self.build != "24A434" => scratch.join(format!("jc-{}", self.build)),
            _ => scratch.join("jitcache"),
        };
        if !self.build.is_empty() && self.build != "24A434" && self.cfg.var("X86SIM_A64_JITCACHE_DIR").is_empty() {
            self.cfg.set("X86SIM_A64_JITCACHE_DIR", jc.to_string_lossy());
        }
        let prefix = self.d.prefix.clone();
        self.cfg.set("DPREFIX", prefix.to_string_lossy());
        self.cfg.set("X86SIM_DPREFIX", prefix.to_string_lossy());
        // Metal for every process by default, as Apple's simulator always has a device; software rendering below when
        // mtlvk does not start. With no MTLDevice iconservicesagent crashed in CoreUI (Settings' gray row icons) and
        // WebGL had no context. visionOS needs it (wakeboardd's Metal compositor).
        if !self.cfg.is_set("X86SIM_METAL") {
            self.cfg.set("X86SIM_METAL", "all");
        }
        // Real shared boot sum VmRSS at home is ~8.4-9.4 GB (PSS/cgroup ~4.6 GB): 12G does not OOM on the sum-RSS guests
        if !self.cfg.is_set("X86SIM_MEM_MAX") {
            self.cfg.set("X86SIM_MEM_MAX", "12G");
        }
        std::env::set_current_dir(&root)?;
        std::fs::create_dir_all(&st)?;
        std::fs::create_dir_all(&dev)?;
        let _ = std::fs::remove_file(failure_file(&st));
        // Speed 22: the booted device, for the CLI (input socket, logs) and the launcher
        std::fs::write(st.join("device"), format!("{}\n", dev.display()))?;
        for e in std::fs::read_dir(dev.join("data/var/log")).into_iter().flatten().flatten() {
            if e.path().extension().is_some_and(|x| x == "log") && !e.path().is_dir() {
                let _ = std::fs::remove_file(e.path());
            }
        }
        crate::log::to_file("prefetch", &st.join("prefetch.log"), false);
        let mtlvk_bin = self.gpu_helper(&st, &prefix);
        if self.platform == "xros" && !self.metal() {
            return Err(fail(1, "x86sim boot: visionOS needs Metal (X86SIM_METAL=all and a working mtlvk); not booting without it"));
        }
        let fm_mac = match self.cfg.var("X86SIM_FM_RELAY").as_str() {
            "" | "0" => String::new(),
            "1" | "on" | "mac" => self.cfg.var("X86SIM_MAC"),
            m => m.to_string(),
        };
        let f = self.write_device(&dev, &fm_mac, extra)?;
        // Speed 8: the container gets a private /dev/shm (darlingserver): its remount no longer stacks a tmpfs over the
        // host's /dev/shm, and two devices' shm objects stay apart
        self.cfg.set("X86SIM_PRIVATE_SHM", "1");
        // Speed 28: the AOT image's huge-page copy: a boot retries a copy the last one dropped for lack of 2 MB pages
        for e in std::fs::read_dir("/tmp/x86sim-a64-img").into_iter().flatten().flatten() {
            if e.path().extension().is_some_and(|x| x == "small") {
                let _ = std::fs::remove_file(e.path());
            }
        }
        let senv = sim_env(&dev);
        self.ring_links(&senv);
        let keep_widgets = if f.keep_widgets && self.cfg.var("A64_KEEP_WIDGETS").is_empty() { "1".into() } else { self.cfg.var("A64_KEEP_WIDGETS") };
        if keep_widgets != "1" && self.platform == "ios" {
            prep::icon_state(&dev.join("data/Library/SpringBoard"), &sim_var(&senv, "SIMULATOR_LEGACY_ASSET_SUFFIX"), &self.runtime.join("System/Library/CoreServices/SpringBoard.app"))?;
        }
        prep::accessibility_off(&dev.join("data/Library/Preferences/com.apple.Accessibility.plist"))?;
        // VoiceOver a test turned on (XCUIDevice voiceOverService) and left on: it cannot run here (core axreset.rs)
        let vo = crate::axreset::clear_offline(&dev)?;
        if !vo.is_empty() {
            info!("VoiceOver preferences left on by automation cleared ({})", vo.join(", "));
        }
        let udid = sim_var(&senv, "SIMULATOR_UDID");
        let lsim_log = prefix.join(format!("private/var/tmp/com.apple.CoreSimulator.SimDevice.{udid}/launchd.log"));
        for s in ["", ".1", ".2"] {
            let _ = std::fs::remove_file(format!("{}{s}", lsim_log.display()));
        }
        self.slim_park(&dev, &scratch, &f)?;
        let senv = sim_env(&dev);
        let darling = PathBuf::from(self.cfg.var("X86SIM_DARLING"));
        container::stop(&darling, &dev, &st, &prefix);
        stop_services(&st);
        self.write_prefix(&root, &dev, &prefix);
        self.start_services(&st, &prefix, &fm_mac, &dev);
        let cmdfile = self.write_cmdfile(&root, &dev, &st, &senv, &fm_mac)?;
        // Speed 14: fixed placement of non-cache Mach-Os (core placement.rs): the jitcache dir gets the committed table
        // when it has none (it is part of the JIT cache key: the AOT image must be built with the same one)
        std::fs::create_dir_all(&jc)?;
        if !jc.join("placement.txt").exists() {
            let b = if self.build.is_empty() { "24A434" } else { &self.build };
            let _ = std::fs::copy(root.join(format!("cli/libexec/arm64/placement-{b}.txt")), jc.join("placement.txt"));
        }
        // Speed 14: the early set (pages in first-touch order up to ~home) is read in that order here, outside the
        // IO-capped scope: ~1-2 s of sequential reads instead of ~10-20 s at 40 MB/s. The rest (prefetch.hot) stays a
        // capped readahead inside the scope. A64_PREFETCH_EARLY_CAPPED=1: the early set capped too.
        let prefetch = self.cfg.var("A64_PREFETCH") != "0";
        let mut hot = vec![st.join("prefetch.early"), st.join("prefetch.hot")];
        if prefetch && self.cfg.var("A64_PREFETCH_EARLY_CAPPED") != "1" && hot[0].exists() {
            let early = hot.remove(0);
            std::thread::spawn(move || {
                if let Some(n) = crate::services::prefetch::read_ordered(&early.to_string_lossy()) {
                    info!(component = "prefetch", "read {} MB", n >> 20);
                }
            });
        }
        let hot = if prefetch { hot.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join(" ") } else { String::new() };
        self.start_container(&st, &prefix, &cmdfile, &hot)?;
        // the container must start the phone: one that did not is stopped (its scope goes with it), and this boot
        // ends with the reason (exit 1) instead of watching a phone "starting" for good
        let limit: f64 = self.cfg.or("A64_LAUNCH_WAIT", "300").parse().unwrap_or(300.0);
        if self.keep {
            let launched = await_launch(&|| crate::devlife::running(&dev), &|| !container::launchers(&darling, &dev, &st, &prefix).is_empty(), 60.0, limit, Duration::from_secs(1));
            if let Err(why) = launched {
                return Err(self.launch_failed(&dev, &st, &prefix, &darling, &why));
            }
        }
        let mut watches = vec![];
        if let (true, Some(bin)) = (self.metal() && self.cfg.var("A64_MTLVK_WATCH") != "0", mtlvk_bin.filter(|b| is_exec(b))) {
            if let Some(sock) = self.cfg.env.get("X86SIM_MTLVK_SOCKET").cloned() {
                let (env, p, log) = (self.cfg.pairs(), prefix.clone(), st.join("mtlvk-watch.log"));
                watches.push(std::thread::spawn(move || mtlvk::watch(&bin, Path::new(sock.strip_suffix(".sock").unwrap_or(&sock)), &p, &env, &log)));
            }
        }
        if let Some(t) = self.aot_upkeep(&dev, &st, &prefix, &jc) {
            watches.push(t);
        }
        if prefetch {
            watches.push(self.prefetch_record(&root, &st, &jc));
        }
        // a boot that stalls before home (no frame in 3 min with no new process for 1 min, or no CPU for 30 s): diagnostics + one restart
        if let Some(why) = crate::bootwatch::last_restart(&dev).filter(|(t, _)| crate::services::now() - t < 120.0).map(|(_, w)| w) {
            info!(component = "bootwatch", "this boot restarts one that stalled: {why}");
        }
        if self.cfg.or("A64_BOOTWATCH", "1") == "1" {
            let (dev, st, p) = (dev.clone(), st.clone(), prefix.clone());
            watches.push(std::thread::spawn(move || crate::bootwatch::guard(&dev, &st, &p)));
        }
        std::thread::sleep(Duration::from_secs(self.secs));
        copy_launchd_log(&lsim_log, &st.join("launchd.log"));
        summary(&st, &prefix);
        if !self.keep {
            container::stop(&darling, &dev, &st, &prefix);
            mtlvk::stop_all(&st, Some(&prefix));
            stop_services(&st);
            return Ok(0);
        }
        // the container runs: it holds its slot itself
        let _ = crate::limits::release(&dev.to_string_lossy(), Some(std::process::id() as i64));
        watches.into_iter().for_each(|t| drop(t.join()));
        Ok(0)
    }

    /// A container that did not start the phone (`await_launch`): its reason recorded (<state>/boot-failed, which `x86sim
    /// start` and the pool report), the container stopped with its scope, the boot's services and its slot let go. A
    /// launcher that never saw shellspawn has the phone's own Darling prefix set up anew at the next boot.
    fn launch_failed(&self, dev: &Path, st: &Path, prefix: &Path, darling: &Path, why: &str) -> anyhow::Error {
        let said = launcher_said(st);
        let why = if said.is_empty() { why.to_string() } else { format!("{why}: {said}") };
        let _ = std::fs::write(failure_file(st), format!("{:.0}\n{why}\n", crate::services::now()));
        warn!("{}: {why}; stopping its container", dev.display());
        container::stop(darling, dev, st, prefix);
        mtlvk::stop_all(st, Some(prefix));
        stop_services(st);
        let _ = crate::limits::release(&dev.to_string_lossy(), Some(std::process::id() as i64));
        let id = dev.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let mut msg = format!("x86sim boot: {id} did not start: {why}");
        if said.contains("shellspawn") && same_path(prefix, &crate::instance::own_prefix(&id)) && id != "device-a64" {
            match crate::instance::reset_prefix(&id) {
                Ok(left) => {
                    msg += &format!("; its Darling prefix {} is set up anew at its next boot", prefix.display());
                    if let Some(l) = left {
                        warn!("the old prefix could not all be removed: {}", l.display());
                    }
                }
                Err(e) => warn!("setting up the prefix anew: {e:#}"),
            }
        }
        fail(1, msg)
    }

    /// The GPU helper this boot renders through (sets X86SIM_MTLVK_SOCKET, or X86SIM_METAL=0); returns mtlvk's path
    fn gpu_helper(&mut self, st: &Path, prefix: &Path) -> Option<PathBuf> {
        let key = mtlvk::key(Some(self.cfg.var("MTLVK_DEVICE_ID")).filter(|v| !v.is_empty()).as_deref(), Some(&self.cfg.var("MTLVK_DEVICE")));
        let m = st.join(format!("mtlvk{key}"));
        let sock = |b: &Path| PathBuf::from(format!("{}.sock", b.display()));
        // past sockaddr_un's 104 bytes no process in the phone gets a Metal device: said loudly, it degrades silently
        let inside = format!("{DV}{}", sock(&m).display());
        if inside.len() > 103 {
            warn!("Metal will be off in this phone: its GPU helper's socket path is {} bytes in the phone (more than 103): {inside}", inside.len());
        }
        if !self.metal() {
            return None;
        }
        // a paired device booted with its partner (crate::pairs, "boot together"): A64_MTLVK_WAIT=<the partner's state
        // dir> waits up to 30 s for the partner's boot to bring up its helper for this GPU and shares it (~370 MB less)
        let wait = self.cfg.var("A64_MTLVK_WAIT");
        if !wait.is_empty() && self.cfg.var("A64_MTLVK_SOCKET").is_empty() {
            let w = Path::new(&wait).join(format!("mtlvk{key}"));
            match (0..60).find_map(|i| {
                if i > 0 {
                    std::thread::sleep(Duration::from_millis(500));
                }
                mtlvk::live(&w)
            }) {
                Some(_) => self.cfg.set("A64_MTLVK_SOCKET", sock(&w).to_string_lossy()),
                None => info!("no mtlvk at {} after 30 s: starting this boot's own", w.display()),
            }
        }
        let bin = PathBuf::from(self.cfg.or("MTLVK", &self.cfg.var("X86SIM_MTLVK")));
        let shared = self.cfg.var("A64_MTLVK_SOCKET");
        if !shared.is_empty() {
            if std::fs::metadata(&shared).is_ok_and(|m| std::os::unix::fs::FileTypeExt::is_socket(&m.file_type())) {
                self.cfg.set("X86SIM_MTLVK_SOCKET", &*shared);
                info!("sharing mtlvk at {shared}, Metal for: {}", self.cfg.var("X86SIM_METAL"));
            } else {
                warn!("A64_MTLVK_SOCKET {shared} is not a socket: software rendering");
                self.cfg.set("X86SIM_METAL", "0");
            }
            return Some(bin);
        }
        self.cfg.set("X86SIM_MTLVK_SOCKET", sock(&m).to_string_lossy());
        // (held until the helper is up: the watches of the phones rendering through it wait for this one)
        let held = mtlvk::lock(&m);
        match mtlvk::live(&m) {
            // another phone renders through this state dir's helper for this GPU: use it too (a new one would take
            // theirs down)
            Some(pid) if mtlvk::users(&sock(&m), Some(prefix)) > 0 => info!("reusing mtlvk (pid {pid}), other phones use it"),
            _ => {
                mtlvk::stop(&m, Some(prefix));
                if is_exec(&bin) {
                    mtlvk::start(&bin, &m, &self.cfg.pairs(), false);
                }
            }
        }
        drop(held);
        match mtlvk::live(&m) {
            Some(pid) => info!("mtlvk up (pid {pid}, GPU {}), Metal for: {}", self.cfg.or("MTLVK_DEVICE_ID", "auto"), self.cfg.var("X86SIM_METAL")),
            None => {
                // without Metal Core Image has no images either, and UI tests' accessibility audits crash testmanagerd
                if is_exec(&bin) {
                    warn!("Metal off in this phone: mtlvk did not start ({}, see {}.log): software rendering", bin.display(), m.display());
                } else {
                    warn!("Metal off in this phone: no mtlvk at {} (build it: cd linux/mtlvk && cargo build --release; or set X86SIM_MTLVK): software rendering", bin.display());
                }
                self.cfg.set("X86SIM_METAL", "0");
                mtlvk::stop(&m, Some(prefix));
            }
        }
        Some(bin)
    }

    /// The device's job list (jobs.rs), its pairing, then mksimdevice
    fn write_device(&mut self, dev: &Path, fm_mac: &str, extra: &[String]) -> Result<jobs::Features> {
        // input, decided at every boot (a user who sets up Xcode.xip later gets Apple's at the next boot): Apple's
        // SimulatorHID when its parts are set up, else x86Sim's own (applesim::hid; X86SIM_HID=auto|apple|own|0)
        let hid = crate::applesim::hid(self.platform, &self.cfg.var("X86SIM_HID"));
        match &hid {
            crate::applesim::Hid::None(why) => warn!("NO INPUT on this phone (no touches, keys or buttons): {why}"),
            crate::applesim::Hid::Own(_) if crate::applesim::problem(Some(self.platform)).is_some() => {
                info!("input: {} (Apple's from Xcode.xip is not set up: {})", hid.describe(), crate::applesim::FIX)
            }
            _ => info!("input: {}", hid.describe()),
        }
        // simctl's app commands (install, launch, terminate, listapps, openurl, push, ...), decided the same way: Apple's
        // CoreSimulatorBridge when its parts are set up, else x86Sim's own in host/openurl (applesim::bridge;
        // X86SIM_BRIDGE=auto|apple|own|0)
        let bridge = crate::applesim::bridge(self.platform, &self.cfg.var("X86SIM_BRIDGE"));
        match &bridge {
            crate::applesim::Bridge::None(why) => warn!("NO APP COMMANDS on this phone (install, launch, openurl, ...): {why}"),
            crate::applesim::Bridge::Own if crate::applesim::bridge(self.platform, "auto") == crate::applesim::Bridge::Own => {
                info!("app commands: {} (Apple's CoreSimulatorBridge from Xcode.xip is not set up: {})", bridge.describe(), crate::applesim::FIX)
            }
            _ => info!("app commands: {}", bridge.describe()),
        }
        let mut jobs = jobs::list(self.platform, &self.hostdir, &self.cfg.or("A64_JOBS", "std"), !fm_mac.is_empty(), matches!(hid, crate::applesim::Hid::Apple(_)));
        let f = jobs::features(dev);
        if !f.changed.is_empty() {
            info!("features changed from the defaults: {}", f.changed.join(" "));
        }
        if f.wallpaper_once {
            info!("no wallpaper snapshot for this screen: PosterBoard runs this boot to make one");
        }
        jobs.extend(f.add.iter().cloned());
        for j in self.cfg.var("A64_DROP").split_whitespace().map(str::to_string).chain(f.drop.iter().cloned()) {
            jobs::drop(&mut jobs, &j);
        }
        if self.platform != "ios" {
            let gone = jobs::keep_shipped(&mut jobs, &self.runtime);
            if !gone.is_empty() {
                info!("not in this {} runtime: {}", self.platform, gone.join(" "));
            }
        }
        // Speed 10: A64_CLONE_FROM=<device dir> starts a new device (no data/ yet) from a copy of that device's data/,
        // like simctl clone (a fresh device's first boot otherwise builds the LaunchServices database for ~80 s)
        let from = self.cfg.var("A64_CLONE_FROM");
        if !from.is_empty() && !dev.join("data").is_dir() && Path::new(&from).join("data/var/db/lsd").is_dir() {
            let ok = Command::new("cp").args(["-a", "--reflink=auto"]).arg(Path::new(&from).join("data")).arg(dev.join("data")).status().is_ok_and(|s| s.success());
            if !ok {
                return Err(fail(1, format!("x86sim boot: copying {from}/data failed")));
            }
            for g in ["var/log", "var/run", "tmp", "simhid.sock", "framebuffer.bgra"] {
                let p = dev.join("data").join(g);
                let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
            }
            ["var/log", "var/run", "tmp"].iter().for_each(|g| drop(std::fs::create_dir_all(dev.join("data").join(g))));
            info!("cloned data/ from {from}");
        }
        if matches!(self.platform, "ios" | "watchos") {
            self.pair_jobs(dev, &mut jobs)?;
        }
        jobs.extend(extra.iter().cloned());
        // Speed 21: os_log DT mode (formatted text of every log call on the job's stderr log) is off by default: it was
        // ~25% of SpringBoard's CPU per tap. X86SIM_NODT= (empty) brings it back, X86SIM_NODT=all,-<label> for one job.
        let mut env = self.cfg.env.clone();
        env.insert("X86SIM_NODT".into(), self.cfg.all.get("X86SIM_NODT").cloned().unwrap_or_else(|| "all".into()));
        env.insert("X86SIM_JOBLOG".into(), "1".into());
        // mksimdevice points backboardd at the SimulatorHID chosen above (the job list matches it) and adds the Bridge chosen
        // above, both as chosen here (the paths too: the parts may change in between), and records them in sim.env
        env.insert(crate::applesim::HID_USE.into(), hid.record());
        env.insert(crate::applesim::BRIDGE_USE.into(), bridge.record());
        crate::mksimdevice::make(dev, &jobs, &crate::mksimdevice::Env::of(&env)).map_err(|e| fail(1, format!("x86sim boot: mksimdevice: {e:#}")))?;
        Ok(f)
    }

    /// A watch paired with an iPhone (x86sim pair, crate::pairs; var/device_pairs.json as Apple's device_set.plist
    /// DevicePairs). On a Mac CoreSimulatorService hands each device the other's ids_simd port and has its
    /// CoreSimulatorBridge connect IDS to it and make it NanoRegistry's active pair, every boot of the pair. Here
    /// pairsimhost (host/pairsimhost, RunAtLoad) does both: it holds com.apple.IDSSimRPC.remote.<peer> and carries the
    /// messages over a Unix socket (<sockdir>/<UDID>.sock) to the peer's pairsimhost, which hands them to its ids_simd.
    /// A device unpaired since its last boot (pair-cleanup, written by unpair) runs it once to remove the stale
    /// NanoRegistry pairing. <device>/pair-boot: the pairing this boot runs with (a change since is pending).
    fn pair_jobs(&mut self, dev: &Path, jobs: &mut Vec<String>) -> Result<()> {
        let udid = sim_var(&sim_env(dev), "SIMULATOR_UDID");
        let pairs = crate::pairs::list();
        let pair = Some(&udid).filter(|u| !u.is_empty()).and_then(|u| crate::pairs::boot_pair(&pairs, u));
        let (peer, active, role) = match pair {
            Some(p) => (p.peer_of(&udid).unwrap_or("").to_string(), p.active, if p.phone == udid { "phone" } else { "watch" }),
            None => (String::new(), false, ""),
        };
        std::fs::write(dev.join("pair-boot"), format!("{peer} {}\n", active as u8))?;
        if peer.is_empty() && !dev.join("pair-cleanup").exists() {
            return Ok(());
        }
        let sd = crate::pairs::sock_dir();
        std::fs::create_dir_all(&sd)?;
        let mut pj = format!("com.x86sim.pairsimhost=host/pairsimhost/{}/pairsimhost|load|env:PAIRSIM_CLEANUP={DV}{}/pair-cleanup", self.hostdir, dev.display());
        if !peer.is_empty() {
            let s = |u: &str| format!("{DV}{}/{u}.sock", sd.display());
            pj += &format!("|mach:com.apple.IDSSimRPC.remote.{peer}|env:PAIRSIM_PEER={peer}|env:PAIRSIM_ACTIVE={}|env:PAIRSIM_SOCK={}|env:PAIRSIM_PEER_SOCK={}", active as u8, s(&udid), s(&peer));
        }
        // nanoprefsyncd (both, as on Apple's paired sims; on demand here): the paired devices' preference sync, which the
        // watch faces' backups and settings use. pairedsyncd (iPhone only, as on Apple's): PairedSync's state.
        let pj_jobs: &[&str] = if self.platform == "watchos" {
            &["com.apple.ids_simd", "com.apple.identityservicesd", "com.apple.apsd", "com.apple.appconduitd", "com.apple.gizmoappd", "com.apple.nanoprefsyncd"]
        } else {
            &["com.apple.ids_simd", "com.apple.identityservicesd", "com.apple.apsd", "com.apple.appconduitd", "com.apple.companionappd", "com.apple.nanoprefsyncd", "com.apple.pairedsyncd"]
        };
        jobs.extend(pj_jobs.iter().map(|j| j.to_string()));
        jobs.push(pj);
        // appconduitd at boot (RunAtLoad + KeepAlive as Apple ships it): it tells the watch its apps' iPhone apps are
        // installed and the iPhone which watch apps are; on demand nothing started it and the watch refused companion apps
        let eager = self.cfg.var("X86SIM_EAGER_JOBS");
        self.cfg.set("X86SIM_EAGER_JOBS", if eager.is_empty() { "com.apple.appconduitd".into() } else { format!("{eager},com.apple.appconduitd") });
        if !peer.is_empty() {
            info!("paired ({role}) with {peer}{}", if active { "" } else { ", inactive pair" });
        }
        Ok(())
    }

    /// One /dev/shm link per phone, named after its ring (the launcher's SIMFB_RING_LINUX); the frame ring itself is in
    /// /run/user. A SIMFB_RING_LINUX naming another phone's link (the generic default from the environment) is left
    /// alone: re-pointing it made the main phone's viewers and the gate read a second phone's screen.
    fn ring_links(&self, senv: &[String]) {
        let ring = sim_var(senv, "SIMFB_RING");
        let Some(ring) = ring.strip_prefix(DV).filter(|r| !r.is_empty()) else { return };
        let name = Path::new(ring).file_name().unwrap_or_default();
        let lnk = |at: &Path| {
            let _ = std::fs::remove_file(at);
            let _ = std::os::unix::fs::symlink(ring, at);
        };
        lnk(&Path::new("/dev/shm").join(name));
        let linux = self.cfg.var("SIMFB_RING_LINUX");
        if !linux.is_empty() && linux != ring && Path::new(&linux).file_name() == Some(name) {
            lnk(Path::new(&linux));
        }
    }

    /// The slim park list: path substrings arm64host parks before dyld (A64_PARK, default WidgetRenderer, + the
    /// features'). Not MachServices daemons (cloudd, diagnosticd): a lookup succeeds, then clients block forever on the
    /// unreplied port. Speed 15: Spotlight is no longer parked (the home screen's Search pill showed nothing).
    fn slim_park(&self, dev: &Path, scratch: &Path, f: &jobs::Features) -> Result<()> {
        let base = if self.cfg.is_set("A64_PARK") { self.cfg.var("A64_PARK") } else { "WidgetRenderer".into() };
        let extra: Vec<String> = self.cfg.var("A64_PARK_EXTRA").split(',').filter(|s| !s.is_empty()).map(str::to_string).chain(f.park.iter().cloned()).collect();
        let list = if extra.is_empty() { base } else { format!("{base},{}", extra.join(",")) };
        let list = list.split(',').filter(|p| !f.unpark.iter().any(|u| u == p)).collect::<Vec<_>>().join(",");
        let file = scratch.join("a64-slim-park");
        if self.cfg.or("A64_SLIM", "1") == "1" && self.cfg.or("A64_JOBS", "std") != "full" {
            let mut lines: Vec<String> = sim_env(dev).into_iter().filter(|l| !l.starts_with("X86SIM_A64_SLIM_PARK=")).collect();
            lines.push(format!("X86SIM_A64_SLIM_PARK={list}"));
            std::fs::write(dev.join("sim.env"), lines.join("\n") + "\n")?;
            // launchd does not pass sim.env into job environ; arm64host reads this path
            std::fs::write(file, format!("{list}\n"))?;
        } else {
            let _ = std::fs::remove_file(file);
        }
        Ok(())
    }

    /// The prefix's state before a container starts: the marks of the last boot (Darling pids are reused), the
    /// translator logs (the last boot's kept as x86sim-a64.prev: they were never removed, 7000 files / 253 MB in a
    /// day), Darling's pieces (prep::heal), its own daemons, the host bundles, preferences
    fn write_prefix(&self, root: &Path, dev: &Path, prefix: &Path) {
        let run = prefix.join("private/var/run");
        for m in ["x86sim-suspended", "x86sim-jetsam", "x86sim-iopol"] {
            let _ = std::fs::remove_dir_all(run.join(m)).or_else(|_| std::fs::remove_file(run.join(m)));
        }
        let _ = std::fs::remove_file(run.join("x86sim-unsupported.log"));
        let tl = prefix.join("private/var/tmp/x86sim-a64");
        if tl.is_dir() {
            let prev = prefix.join("private/var/tmp/x86sim-a64.prev");
            let _ = std::fs::remove_dir_all(&prev);
            let _ = std::fs::rename(&tl, &prev);
            let _ = std::fs::create_dir_all(&tl);
        }
        let lower = PathBuf::from(self.cfg.or("X86SIM_DARLING_ROOT", &root.join("darling-prefix/libexec/darling").to_string_lossy()));
        let heal = self.cfg.var("A64_PREFIX_HEAL");
        if heal != "0" {
            prep::heal(root, &lower, prefix, heal == "force");
        }
        // A64_HOST_DAEMONS=all: every job as installed
        let r = if self.cfg.var("A64_HOST_DAEMONS") == "all" {
            std::fs::read_dir(prefix.join("System/Library/LaunchDaemons"))
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "plist"))
                .for_each(|e| drop(std::fs::remove_file(e.path())));
            Ok(())
        } else {
            prep::host_daemons(&lower, prefix)
        };
        let r = r.and_then(|_| prep::host_bundles(&self.runtime, prefix, &lower, root));
        // TextToSpeech's voice database is refilled at every start, each loader skipped when com.apple.SpeakSelection's
        // PreferencesLastLoadedOn says it loaded in this boot: the value is kern.boottime, the Linux host's for every
        // device boot, so after the first boot speechVoices() stayed empty. A device boot is a new boot for it.
        let r = r.and_then(|_| prep::drop_prefs(&dev.join("data/Library/Preferences/com.apple.SpeakSelection.plist"), &["PreferencesLastLoadedOn"], None));
        let r = r.and_then(|_| prep::network_extension(&prefix.join("Library/Preferences/com.apple.networkextension.plist")));
        if let Err(e) = r {
            warn!("prefix: {e:#}");
        }
    }

    /// The boot's host services: simaudio (Speed 27: the audio devices a Mac's CoreSimulator/coreaudiod provide; its
    /// tap lets x86sim serve play the phone in a browser; X86SIM_AUDIO=1 also plays it on PipeWire and records the host's
    /// microphone), jetsam (Speed 23: reclaims extensions and older background apps RunningBoard keeps suspended, as a
    /// device's memorystatus does; X86SIM_JETSAM=0 off), mDNSResponder (Speed 26: the host's DNS the simulator's
    /// libsystem_dnssd talks to; X86SIM_MDNS=0 none), and the FoundationModels relay (X86SIM_FM_RELAY: a Mac with Apple
    /// Intelligence runs the model, as Apple's simulators run it on theirs)
    fn start_services(&self, st: &Path, prefix: &Path, fm_mac: &str, dev: &Path) {
        let os = |s: &Path| s.as_os_str().to_owned();
        let play = if matches!(self.cfg.or("X86SIM_AUDIO", "0").as_str(), "0") { "0" } else { "1" };
        service(&self.cfg, st, "simaudio", &[&*os(Path::new("simaudio")), &os(&st.join("simaudio.sock"))], &[("X86SIM_AUDIO_PLAYBACK", play)]);
        if self.cfg.var("X86SIM_JETSAM") != "0" {
            service(&self.cfg, st, "jetsam", &["jetsam".as_ref()], &[]);
        }
        if self.cfg.var("X86SIM_MDNS") != "0" {
            service(&self.cfg, st, "mdnsresponder", &["mdnsresponder".as_ref(), &os(&st.join("mDNSResponder"))], &[]);
        }
        // generativeexperiencesd keeps the host model's availability in /var/mobile/Library/AppleIntelligencePlatform by
        // absolute path (on a Mac the host's, which it may not write): here it outlived the boot, and apps saw the model
        // available without the relay (ModelManagerError 1008 instead of modelNotReady)
        let _ = std::fs::remove_dir_all(prefix.join("var/mobile/Library/AppleIntelligencePlatform"));
        if !fm_mac.is_empty() {
            service(&self.cfg, st, "fmrelay", &["fmrelay".as_ref(), &os(&st.join("fmrelay.sock")), fm_mac.as_ref()], &[]);
        } else {
            // nor its availability cache from a boot with the relay (com.apple.gms.* in its domain and the global one)
            let prefs = dev.join("data/Library/Preferences");
            let _ = std::fs::remove_file(prefs.join("com.apple.gms.availability.plist"));
            let _ = prep::drop_prefs(&prefs.join(".GlobalPreferences.plist"), &[], Some("com.apple.gms."));
        }
        // the services' sockets before the first guest looks for them
        for _ in 0..20 {
            if st.join("simaudio.sock").exists() && (self.cfg.var("X86SIM_MDNS") == "0" || st.join("mDNSResponder").exists()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The command the container's shell runs (`darling shell sh -c`): the guest-side links (missing non-`/home` host
    /// roots and non-hidden `$HOME` workspace subdirectories, the photo library, DNS, the relay), the time zone, the
    /// os_log marker, then simhost with launchd_sim
    fn write_cmdfile(&self, root: &Path, dev: &Path, st: &Path, senv: &[String], fm_mac: &str) -> Result<PathBuf> {
        let mut pre = String::new();
        // Mirror dev/macos.rs link_roots inside the booted container once Darling has mounted/initialized the root
        // (safe across system, userns, and nonroot modes without touching Darling's /tmp, /var, /etc, /usr, ...):
        // Swift Testing #filePath and XCTest host fixture paths under /srv, /mnt, /opt, /workspaces, etc. resolve
        // natively through /Volumes/SystemRoot without rewriting debug/coverage paths via -file-prefix-map.
        // Never symlink top-level /home -> /Volumes/SystemRoot/home: doing so breaks iOS InstallCoordination
        // (IXErrorDomain code=2: Failed to create IXPlaceholder). Keep /home and /home/<user> as real directories
        // and link only non-hidden workspace subdirectories under host $HOME (skipping dotfiles, caches, and loops).
        pre += &self.root_links();
        // mksimdevice seeds Apple's SampleContent into <device>/data/Media, while assetsd and Photos read
        // /var/mobile/Media inside Darling: linked when missing, empty, or a link (an older prefix's library is kept)
        std::fs::create_dir_all(dev.join("data/Media"))?;
        pre += &format!(
            r#"mkdir -p /var/mobile; if [ -L /var/mobile/Media ]; then rm -f /var/mobile/Media; elif [ -d /var/mobile/Media ] && [ -z "$(ls -A /var/mobile/Media 2>/dev/null)" ]; then rmdir /var/mobile/Media; fi; [ -e /var/mobile/Media ] || ln -s "{DV}{}/data/Media" /var/mobile/Media; "#,
            dev.display()
        );
        if self.cfg.var("X86SIM_MDNS") != "0" {
            pre += &format!("ln -sf '{DV}{}/mDNSResponder' /var/run/mDNSResponder; ", st.display());
        }
        if !fm_mac.is_empty() {
            pre += &format!("ln -sf '{DV}{}/fmrelay.sock' /var/run/x86sim-fmrelay.sock; ", st.display());
        }
        // the phone's own time zone (x86sim timezone ZONE: <device>/timezone), else the host's (as a Mac's simulator)
        let host_tz = std::fs::canonicalize("/etc/localtime").ok().and_then(|p| p.to_string_lossy().split_once("/zoneinfo/").map(|(_, z)| z.to_string()));
        let own = std::fs::read_to_string(dev.join("timezone")).ok().map(|s| s.trim().to_string()).filter(|z| !z.is_empty() && Path::new("/usr/share/zoneinfo").join(z).exists());
        if let Some(tz) = own.or(host_tz).filter(|z| Path::new("/usr/share/zoneinfo").join(z).is_file()) {
            pre += &format!("ln -sf '/usr/share/zoneinfo/{tz}' /private/etc/localtime; ");
        }
        // os_log on in every process, as in Apple's simulator; X86SIM_OS_LOG=off: the quiet mode (libsimshim reads this
        // marker in the container). Made from inside, once Darling has the prefix: a host-side file in a new device's
        // prefix stops its initialization.
        pre += if self.cfg.var("X86SIM_OS_LOG") == "off" { ": > /private/var/tmp/x86sim-os-log-off; " } else { "rm -f /private/var/tmp/x86sim-os-log-off; " };
        // Platforms 1: tvOS / watchOS launchd_sim has only the system domain, which stays in bootstrap mode until the
        // host's MIG 700: simhost sends it. A64_BOOTSTRAP_DONE=1: on iOS too.
        if self.platform != "ios" || self.cfg.var("A64_BOOTSTRAP_DONE") == "1" {
            pre += "SIMHOST_BOOTSTRAP_DONE=1 ";
        }
        // (sim.env's records of the boot's choices are for x86sim's own commands, not launchd_sim's environment)
        let records = [crate::applesim::HID_USE, crate::applesim::BRIDGE_USE].map(|k| format!("{k}="));
        let envs: String = senv.iter().filter(|l| !records.iter().any(|r| l.starts_with(r.as_str()))).map(|l| format!("\"{l}\" ")).collect();
        let cmd = format!(
            "{pre}exec \"{DV}{}/host/simhost/simhost\" /usr/bin/env {envs}{} \"{DV}{}/sbin/launchd_sim\" \"{DV}{}/data/var/run/launchd_bootstrap.plist\"\n",
            root.display(),
            self.cfg.var("A64_ENV"),
            self.runtime.display(),
            dev.display()
        );
        let f = st.join("simhost.cmd");
        std::fs::write(&f, cmd)?;
        Ok(f)
    }

    fn root_links(&self) -> String {
        let host_home = Some(self.cfg.var("HOME")).filter(|h| !h.is_empty()).map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(PathBuf::from));
        let prefix_in_view = PathBuf::from(format!("{DV}{}", resolve_path(&self.d.prefix).display()));
        root_links_cmd(DV, "", host_home.as_deref(), Some(&prefix_in_view))
    }

    /// The container, in the scope (container::scope), at the highest OOM score (inherited by darlingserver and every
    /// guest): in a host-wide OOM the kernel takes a guest process (one its launchd restarts), not the shared mtlvk
    /// (2026-11-15: an OOM during parallel boots killed the iphone-duo's mtlvk and every phone rendering through it lost
    /// Metal until rebooted). A64_KEEP=1: it runs up to a day, else SECS + 5 s.
    fn start_container(&self, st: &Path, prefix: &Path, cmdfile: &Path, hot: &str) -> Result<()> {
        let timeout = if self.keep { 86400 } else { self.secs + 5 };
        let me = crate::aot::bin();
        let argv = [me.as_os_str(), "ctl".as_ref(), "boot".as_ref(), "inner".as_ref()];
        let unit = format!("x86sim-{}", std::process::id());
        let mut c = container::scope(&|k| self.cfg.var(k), &unit, &argv);
        crate::oom::record_scope(st, &unit);
        let log = std::fs::File::create(st.join("lsim.out"))?;
        c.env_clear().envs(&self.cfg.env).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
        let t = timeout.to_string();
        for (k, v) in
            [("DPREFIX", &*prefix.to_string_lossy()), ("X86SIM_DARLING", &self.cfg.var("X86SIM_DARLING")), ("A64_TIMEOUT", &t), ("A64_CMDFILE", &cmdfile.to_string_lossy()), ("A64_PREFETCH_HOT", hot)]
        {
            c.env(k, v);
        }
        spawn_detached(&mut c, false, true).context("starting the container")?;
        Ok(())
    }

    /// Speed 18: once the phone is idle, AOT cache upkeep (x86sim aot maintain: an image for the current placement from
    /// the chunks that are up to date, then the cleanup of what nothing uses), then the image checked against this
    /// runtime / placement / codegen (<state>/aot-status.txt, the launcher offers the rebuild). A missing image, one a
    /// translator update made stale, or one far smaller than planned is rebuilt at once (2 builders, nice 19, idle
    /// IO); X86SIM_AOT_AUTOUPDATE=1 also a partly stale one, =0 never. RAM 14: the programs running then are this
    /// runtime's residents, ranked higher for the image (hot.rs RESIDENT_WEIGHT): the union over boots.
    fn aot_upkeep(&self, dev: &Path, st: &Path, prefix: &Path, jc: &Path) -> Option<std::thread::JoinHandle<()>> {
        let aot = crate::aot::bin();
        if !is_exec(&aot) {
            return None;
        }
        // the installed translator must key its cache as x86sim aot names the image (core key.rs): said at once
        if let Some(w) = crate::key::translator_mismatch() {
            warn!("NO AOT IMAGE for this phone's processes: {w}");
        }
        let (dev, st, prefix, jc, env) = (dev.to_path_buf(), st.to_path_buf(), prefix.to_path_buf(), jc.to_path_buf(), self.cfg.env.clone());
        let au = self.cfg.or("X86SIM_AOT_AUTOUPDATE", "translator");
        Some(std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(90));
            // Launch 1: only once the phone is idle (its scope used under half a core over 5 s; at most 5 min more): the
            // check reads the image, its index and every training profile (~7 CPU s, GBs of IO) and landed in the
            // middle of any app opened ~1.5 min after boot
            let stat = container::darlingserver(&prefix).and_then(|d| Proc(d).cgroup()).map(|cg| format!("/sys/fs/cgroup{cg}/cpu.stat"));
            let usage = || stat.as_ref().and_then(|s| std::fs::read_to_string(s).ok()?.lines().find_map(|l| l.strip_prefix("usage_usec ")?.trim().parse::<u64>().ok()));
            for _ in 0..60 {
                let Some(u0) = usage() else { break };
                std::thread::sleep(Duration::from_secs(5));
                if usage().unwrap_or(u0).saturating_sub(u0) < 2_500_000 {
                    break;
                }
            }
            if jc.join("aot").is_dir() {
                let f = jc.join("aot/resident.txt");
                let sock = format!("__mldr_sockpath={}/.darlingserver.sock", prefix.display());
                let mut names: std::collections::BTreeSet<String> = std::fs::read_to_string(&f).unwrap_or_default().lines().map(str::to_string).collect();
                names.extend(Proc::all().filter(|p| p.env().contains(&sock)).filter_map(|p| p.argv().first()?.rsplit('/').next().map(str::to_string)));
                let tmp = f.with_extension(format!("txt.{}", std::process::id()));
                if std::fs::write(&tmp, names.into_iter().filter(|n| !n.is_empty()).map(|n| n + "\n").collect::<String>()).is_ok() {
                    let _ = std::fs::rename(&tmp, &f);
                }
            }
            let run = |args: &[&str], log: &str| {
                let Ok(out) = std::fs::File::create(st.join(log)) else { return };
                let mut c = Command::new("nice");
                c.args(["-n", "19", "ionice", "-c", "3"]).arg(&aot).arg("aot").arg("--jc").arg(&jc).arg("--device").arg(&dev).args(args);
                let _ = c.env_clear().envs(&env).stdin(Stdio::null()).stdout(out.try_clone().expect("log")).stderr(out).status();
            };
            run(&["maintain"], "aot-maintain.log");
            run(&["status"], "aot-status.txt");
            let status = std::fs::read_to_string(st.join("aot-status.txt")).unwrap_or_default();
            let stale = status.lines().any(|l| (l.starts_with("image ") && l.ends_with("(missing)")) || l.contains("[translator update") || l.starts_with("warning: the image holds"));
            if (au == "1" && status.contains("need rebuilding")) || (au == "translator" && stale) {
                run(&["update", "--workers", "2"], "aot-update.log");
            }
        }))
    }

    /// Speed 11/14: what this boot's processes mapped, for the next boot's prefetch: prefetch.early = the pages present
    /// up to A64_PREFETCH_EARLY_SECS (default 24, ~home), snapshotted every 3 s and saved by first-touch time (also every
    /// other mapped file of the runtime, the jitcache dir and the darling prefix: what the boot otherwise faults in at
    /// the scope's 40 MB/s); prefetch.hot = everything mapped 60 s in (read after, capped)
    fn prefetch_record(&self, root: &Path, st: &Path, jc: &Path) -> std::thread::JoinHandle<()> {
        let cache = self.runtime.join("System/Library/Caches/com.apple.dyld");
        let mut files: Vec<String> = std::fs::read_dir(&cache)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("dyld_sim_shared_cache_arm64"))
            .map(|e| e.path().to_string_lossy().into_owned())
            .collect();
        files.extend(
            std::fs::read_dir(jc)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.to_string_lossy().ends_with(".map") || p.to_string_lossy().ends_with(".map.idx"))
                .map(|p| p.to_string_lossy().into_owned()),
        );
        files.sort();
        let mut early = files.clone();
        early.extend([format!("{}/", self.runtime.display()), format!("{}/", jc.display()), format!("{}/", root.join("darling-prefix").display())]);
        let secs: f64 = self.cfg.or("A64_PREFETCH_EARLY_SECS", "24").parse().unwrap_or(24.0);
        let st = st.to_path_buf();
        std::thread::spawn(move || {
            let _c = crate::log::component("prefetch");
            // SAFETY: plain libc calls on this thread
            unsafe { libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as u32, 19) };
            let e = crate::services::prefetch::record_seq(&st.join("prefetch.early").to_string_lossy(), secs, 3.0, &early);
            std::thread::sleep(Duration::from_secs_f64((60.0 - secs).max(0.0)));
            let h = crate::services::prefetch::record(&st.join("prefetch.hot").to_string_lossy(), &files);
            if let Some(err) = e.err().or(h.err()) {
                warn!("{err}");
            }
        })
    }
}

fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// launchd_sim's log as of SECS into the boot (its "failed lookup" / repeat lines left out), in the state dir
fn copy_launchd_log(src: &Path, dst: &Path) {
    let t = std::fs::read_to_string(src).unwrap_or_default();
    let _ = std::fs::write(dst, t.lines().filter(|l| !l.contains("failed lookup") && !l.contains("Last log repeated")).map(|l| format!("{l}\n")).collect::<String>());
}

/// SECS into the boot: what launchd spawned and saw exit, launchd_sim's last lines, the container's scope
fn summary(st: &Path, prefix: &Path) {
    let log = std::fs::read_to_string(st.join("launchd.log")).unwrap_or_default();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for l in log.lines().filter(|l| ["Successfully spawned", "exited due", "exited with"].iter().any(|k| l.contains(k))) {
        // "<date> <time> ... [pid] ... because ..., ran for ..." -> the job and what happened
        let l = l.splitn(3, ' ').nth(2).unwrap_or(l).replace("<Notice>: ", "");
        let s = l.split(" because").next().unwrap_or(&l).split(", ran for").next().unwrap_or("");
        // without the pids ("[123]")
        let mut parts = s.split('[');
        let mut s = parts.next().unwrap_or("").to_string();
        for p in parts {
            match p.split_once(']') {
                Some((n, rest)) if n.bytes().all(|c| c.is_ascii_digit()) => s += rest,
                _ => s += &format!("[{p}"),
            }
        }
        *counts.entry(s.chars().take(132).collect()).or_default() += 1;
    }
    println!("== spawns/exits");
    counts.iter().for_each(|(l, n)| println!("{n:7} {l}"));
    println!("== lsim.out (tail)");
    let lsim = std::fs::read_to_string(st.join("lsim.out")).unwrap_or_default();
    lsim.lines().rev().take(5).collect::<Vec<_>>().iter().rev().for_each(|l| println!("{l}"));
    if let Some(cg) = container::darlingserver(prefix).and_then(|d| Proc(d).cgroup()) {
        let r = |f: &str| std::fs::read_to_string(format!("/sys/fs/cgroup{cg}/{f}")).unwrap_or_default().trim().to_string();
        println!("== scope {}: memory.current={} memory.max={}", cg.rsplit('/').next().unwrap_or(""), r("memory.current"), r("memory.max"));
    }
}

/// `x86sim ctl boot scope [--device DIR] CMD...`: CMD in the systemd scope a boot of DIR would get (its own caps, then
/// the configuration's), as this process (the scope's unit: x86sim-<pid>)
pub fn scope_cli(dev: Option<&Path>, cmd: &[String]) -> Result<i32> {
    anyhow::ensure!(!cmd.is_empty(), "x86sim ctl boot scope [--device DIR] CMD...");
    let cfg = Cfg::load(&dev.map(crate::limits::device_vars).unwrap_or_default())?;
    let argv: Vec<&std::ffi::OsStr> = cmd.iter().map(|s| s.as_ref()).collect();
    Err(container::scope(&|k| cfg.var(k), &format!("x86sim-{}", std::process::id()), &argv).env_clear().envs(&cfg.env).exec().into())
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Resolves symlinks along existing ancestors of `p` even when `p` itself does not exist yet.
fn resolve_path(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    loop {
        if let Ok(real) = std::fs::canonicalize(cur) {
            return tail.into_iter().rev().fold(real, |acc, c| acc.join(c));
        }
        let Some(name) = cur.file_name() else { return abs };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else { return abs };
        cur = parent;
    }
}

/// Returns `"/home/<user>"` (or multi-component subpath under `/home`) when host `HOME` lives under `/home/`.
fn home_under_root(home: Option<&Path>) -> Option<String> {
    let home = home?;
    let mut parts = home.components();
    if parts.next()? != std::path::Component::RootDir {
        return None;
    }
    if parts.next()?.as_os_str() != "home" {
        return None;
    }
    let mut rel = String::from("/home");
    let mut count = 0usize;
    for part in parts {
        match part {
            std::path::Component::Normal(s) if !s.is_empty() => {
                let s = s.to_str()?;
                rel.push('/');
                rel.push_str(s);
                count += 1;
            }
            _ => return None,
        }
    }
    (count > 0).then_some(rel)
}

/// POSIX shell snippet run inside Darling (`write_cmdfile`) to:
/// 1. Symlink missing non-`/home` top-level host directories in `view` into `root` (`""` for `/` inside container).
/// 2. Keep `<root>/home` (and `<root>/home/<user>` when `host_home` is under `/home/`) as real directories, healing
///    any stale legacy `<root>/home -> <view>/home` or `/Volumes/SystemRoot/home` symlink.
/// 3. Symlink non-hidden immediate subdirectories of `<view>/home/<user>` into `<root>/home/<user>/<subdir>`,
///    skipping dotfiles, caches, existing entries in `<root>/home/<user>`, and symlink/recursion loops involving
///    `prefix_in_view`, `view`, or host `$HOME`.
fn root_links_cmd(view: &str, root: &str, host_home: Option<&Path>, prefix_in_view: Option<&Path>) -> String {
    let view = if view == "/" { "/" } else { view.trim_end_matches('/') };
    let root = root.trim_end_matches('/');
    let vq = sh_quote(view);
    let rq = sh_quote(root);
    let mut out = format!(
        "_v={vq}; _r={rq}; \
         for _d in \"$_v\"/*; do _b=${{_d##*/}}; case \"$_b\" in ''|.|..|.*|home) continue ;; esac; \
         if [ -d \"$_d\" ] && [ ! -e \"$_r/$_b\" ] && [ ! -L \"$_r/$_b\" ]; then \
         ln -s \"$_d\" \"$_r/$_b\" || echo \"x86sim: could not link $_r/$_b to $_d\" >&2; fi; done; \
         if [ -L \"$_r/home\" ]; then _t=$(readlink \"$_r/home\" 2>/dev/null || true); \
         case \"$_t\" in \"$_v/home\"|\"$_v/home/\"*|/Volumes/SystemRoot/home|/Volumes/SystemRoot/home/*) \
         rm -f \"$_r/home\" || echo \"x86sim: could not remove stale $_r/home link\" >&2 ;; esac; fi; \
         if [ ! -e \"$_r/home\" ] && [ ! -L \"$_r/home\" ]; then \
         mkdir -p \"$_r/home\" || echo \"x86sim: could not create $_r/home\" >&2; fi; "
    );
    if let Some(rel_home) = home_under_root(host_home) {
        let hq = sh_quote(&rel_home);
        let pq = sh_quote(&prefix_in_view.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default());
        out += &format!(
            "_h={hq}; _pq={pq}; \
             if [ -d \"$_r/home\" ] && [ ! -L \"$_r/home\" ]; then \
             if [ -L \"$_r$_h\" ]; then _t=$(readlink \"$_r$_h\" 2>/dev/null || true); \
             case \"$_t\" in \"$_v$_h\"|\"$_v$_h/\"*|\"/Volumes/SystemRoot$_h\"|\"/Volumes/SystemRoot$_h/\"*) \
             rm -f \"$_r$_h\" || echo \"x86sim: could not remove stale $_r$_h link\" >&2 ;; esac; fi; \
             if [ ! -e \"$_r$_h\" ] && [ ! -L \"$_r$_h\" ]; then \
             mkdir -p \"$_r$_h\" || echo \"x86sim: could not create $_r$_h\" >&2; fi; \
             if [ -d \"$_r$_h\" ] && [ ! -L \"$_r$_h\" ]; then \
             for _x in \"$_r$_h\"/.*; do _xb=${{_x##*/}}; case \"$_xb\" in ''|.|..) continue ;; esac; \
             if [ -L \"$_x\" ]; then _t=$(readlink \"$_x\" 2>/dev/null || true); \
             case \"$_t\" in \"$_v\"|\"$_v/\"*|/Volumes/SystemRoot|/Volumes/SystemRoot/*) \
             rm -f \"$_x\" || echo \"x86sim: could not remove stale $_x link\" >&2 ;; esac; fi; done; \
             if [ -d \"$_v$_h\" ]; then \
             _vr=$(cd -P -- \"$_v\" 2>/dev/null && pwd -P) || _vr=$_v; \
             _hr=$(cd -P -- \"$_v$_h\" 2>/dev/null && pwd -P) || _hr=''; \
             _pr=$_pq; \
             if [ -n \"$_pr\" ]; then _p=$_pr; _pt=''; while [ -n \"$_p\" ]; do \
             if [ -d \"$_p\" ] && _r2=$(cd -P -- \"$_p\" 2>/dev/null && pwd -P); then \
             if [ \"$_r2\" = / ]; then _pr=\"/${{_pt#/}}\"; else _pr=\"$_r2$_pt\"; fi; break; fi; \
             if [ \"$_p\" = / ]; then break; fi; _pt=\"/${{_p##*/}}$_pt\"; _p=${{_p%/*}}; [ -n \"$_p\" ] || _p=/; done; fi; \
             for _d in \"$_v$_h\"/*; do _b=${{_d##*/}}; case \"$_b\" in ''|.|..|.*) continue ;; esac; \
             if [ -L \"$_d\" ]; then _lt=$(readlink \"$_d\" 2>/dev/null || true); \
             case \"$_lt\" in \"$_v\"|\"$_v/\"*|\"$_vr\"|\"$_vr/\"*) _dt=$_lt ;; /*) _dt=\"$_v$_lt\" ;; *) _dt=$_d ;; esac; \
             else _dt=$_d; fi; \
             [ -d \"$_dt\" ] || continue; \
             _dr=$(cd -P -- \"$_dt\" 2>/dev/null && pwd -P) || continue; \
             if [ \"$_dr\" = / ] || [ \"$_dr\" = \"$_vr\" ]; then continue; fi; \
             if [ -n \"$_hr\" ]; then \
             case \"$_hr\" in \"$_dr\"|\"$_dr\"/*) continue ;; esac; \
             case \"$_dr\" in \"$_hr/.cache\"|\"$_hr/.cache\"/*|\"$_hr/.local\"|\"$_hr/.local\"/*) continue ;; esac; \
             fi; \
             if [ -n \"$_pr\" ]; then \
             case \"$_dr\" in \"$_pr\"|\"$_pr\"/*) continue ;; esac; \
             case \"$_pr\" in \"$_dr\"/*) continue ;; esac; \
             fi; \
             _dst=\"$_r$_h/$_b\"; \
             if [ ! -e \"$_dst\" ] && [ ! -L \"$_dst\" ]; then \
             ln -s \"$_d\" \"$_dst\" || echo \"x86sim: could not link $_dst to $_d\" >&2; fi; \
             done; fi; fi; fi; "
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #293: a container whose launcher gave up (Darling's "Timed out waiting for shellspawn") is a failed boot at once,
    /// not a phone left "starting"; one that never shows a launcher, or never starts the phone, fails at its limit
    #[test]
    fn launch_waits_end() {
        use std::cell::Cell;
        let ms = Duration::from_millis(1);
        let n = Cell::new(0);
        // the launcher runs, then the phone is up
        let up = || {
            n.set(n.get() + 1);
            n.get() > 3
        };
        assert_eq!(await_launch(&up, &|| true, 60.0, 60.0, ms), Ok(()));
        // the launcher runs for a while, then ends with no phone
        let k = Cell::new(0);
        let launcher = || {
            k.set(k.get() + 1);
            k.get() < 5
        };
        let e = await_launch(&|| false, &launcher, 60.0, 60.0, ms).unwrap_err();
        assert!(e.contains("launcher ended"), "{e}");
        // no launcher ever
        assert!(await_launch(&|| false, &|| false, 0.01, 60.0, ms).unwrap_err().contains("no container launcher"));
        // a launcher that never starts the phone
        assert!(await_launch(&|| false, &|| true, 60.0, 0.02, ms).unwrap_err().contains("did not start within"));
        // the phone came up as the launcher handed over
        let m = Cell::new(0);
        let late = || {
            m.set(m.get() + 1);
            m.get() > 1
        };
        assert_eq!(await_launch(&late, &|| false, 0.0, 60.0, ms), Ok(()));
    }

    #[test]
    fn boot_failure_record() {
        let d = std::env::temp_dir().join(format!("x86sim-bootfail-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(failure(&d, 0.0), None);
        std::fs::write(failure_file(&d), "1000\nthe container's launcher ended without starting the phone: Timed out waiting for shellspawn in container\n").unwrap();
        assert!(failure(&d, 999.0).unwrap().ends_with("Timed out waiting for shellspawn in container"));
        // an older boot's failure is not this one's
        assert_eq!(failure(&d, 1001.0), None);
        std::fs::write(d.join("lsim.out"), "a\n\nSetting up\nTimed out waiting for shellspawn in container\n").unwrap();
        assert_eq!(launcher_said(&d), "a / Setting up / Timed out waiting for shellspawn in container");
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn run_root_links(view: &Path, guest: &Path, host_home: Option<&Path>, prefix_in_view: Option<&Path>) {
        let script = root_links_cmd(&view.display().to_string(), &guest.display().to_string(), host_home, prefix_in_view);
        let st = Command::new("sh").args(["-e", "-c", &script]).status().unwrap();
        assert!(st.success(), "root_links_cmd failed: {st}");
    }

    #[test]
    fn root_links_cmd_links_non_home_roots_and_home_workspaces() {
        let d = std::env::temp_dir().join(format!("x86sim-boot-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (view, guest) = (d.join("SystemRoot"), d.join("guest"));
        for dir in ["srv", "mnt", "media", "data", "opt", "workspaces", "projects", "tmp", "etc"] {
            std::fs::create_dir_all(view.join(dir)).unwrap();
        }
        std::fs::write(view.join("file"), "").unwrap();

        let host_user = view.join("home/alice");
        for sub in ["work", "src", "My Projects", ".cache", ".local", ".config", ".ssh"] {
            std::fs::create_dir_all(host_user.join(sub)).unwrap();
        }
        std::fs::write(host_user.join("README.md"), "").unwrap();
        std::os::unix::fs::symlink(".", host_user.join("self_loop")).unwrap();
        std::os::unix::fs::symlink("/home/alice", host_user.join("abs_home_loop")).unwrap();
        std::os::unix::fs::symlink("/home", host_user.join("parent_home_loop")).unwrap();
        std::os::unix::fs::symlink("/", host_user.join("root_loop")).unwrap();
        std::os::unix::fs::symlink(".cache", host_user.join("cache_alias")).unwrap();
        std::os::unix::fs::symlink(".local/share", host_user.join("local_alias")).unwrap();
        std::fs::create_dir_all(host_user.join(".local/share")).unwrap();

        std::fs::create_dir_all(guest.join("etc")).unwrap();
        std::os::unix::fs::symlink("private/tmp", guest.join("tmp")).unwrap();
        std::fs::create_dir_all(guest.join("home/alice/existing_real")).unwrap();
        std::fs::create_dir_all(host_user.join("existing_real")).unwrap();
        std::fs::write(guest.join("home/alice/existing_file"), "keep").unwrap();
        std::fs::create_dir_all(host_user.join("existing_file")).unwrap();
        // Stale hidden symlink inside prefix should be cleaned up on boot.
        std::os::unix::fs::symlink(view.join("home/alice/.cache"), guest.join("home/alice/.cache")).unwrap();

        let home = Path::new("/home/alice");
        run_root_links(&view, &guest, Some(home), Some(&guest));
        run_root_links(&view, &guest, Some(home), Some(&guest));

        assert!(guest.join("home").is_dir() && !guest.join("home").is_symlink());
        assert!(guest.join("home/alice").is_dir() && !guest.join("home/alice").is_symlink());
        for sub in ["work", "src", "My Projects"] {
            assert_eq!(std::fs::read_link(guest.join("home/alice").join(sub)).unwrap(), host_user.join(sub));
        }
        for skipped in [".cache", ".local", ".config", ".ssh", "README.md", "self_loop", "abs_home_loop", "parent_home_loop", "root_loop", "cache_alias", "local_alias"] {
            assert!(guest.join("home/alice").join(skipped).symlink_metadata().is_err(), "{skipped} should be skipped");
        }
        assert!(guest.join("home/alice/existing_real").is_dir() && !guest.join("home/alice/existing_real").is_symlink());
        assert!(guest.join("home/alice/existing_file").is_file() && !guest.join("home/alice/existing_file").is_symlink());

        for dir in ["srv", "mnt", "media", "data", "opt", "workspaces", "projects"] {
            assert_eq!(std::fs::read_link(guest.join(dir)).unwrap(), view.join(dir));
        }
        assert_eq!(std::fs::read_link(guest.join("tmp")).unwrap(), Path::new("private/tmp"));
        assert!(guest.join("etc").is_dir() && !guest.join("etc").is_symlink());
        assert!(guest.join("file").symlink_metadata().is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn home_under_root_parses_linux_home_paths() {
        assert_eq!(home_under_root(Some(Path::new("/home/alice"))).as_deref(), Some("/home/alice"));
        assert_eq!(home_under_root(Some(Path::new("/home/alice/"))).as_deref(), Some("/home/alice"));
        assert_eq!(home_under_root(Some(Path::new("/home/corp/alice"))).as_deref(), Some("/home/corp/alice"));
        assert_eq!(home_under_root(Some(Path::new("/home"))), None);
        assert_eq!(home_under_root(Some(Path::new("/Users/alice"))), None);
        assert_eq!(home_under_root(Some(Path::new("/root"))), None);
        assert_eq!(home_under_root(None), None);
    }

    #[test]
    fn root_links_cmd_skips_prefix_recursion_loop() {
        let d = std::env::temp_dir().join(format!("x86sim-boot-loop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let view = d.join("SystemRoot");
        let host_user = view.join("home/alice");
        let prefix = host_user.join("scratch/x86sim/a64prefix");
        std::fs::create_dir_all(&prefix).unwrap();
        std::fs::create_dir_all(host_user.join("work")).unwrap();
        std::os::unix::fs::symlink("./scratch/x86sim/a64prefix", host_user.join("prefix_alias")).unwrap();

        run_root_links(&view, &prefix, Some(Path::new("/home/alice")), Some(&prefix));

        assert!(prefix.join("home").is_dir() && !prefix.join("home").is_symlink());
        assert!(prefix.join("home/alice").is_dir() && !prefix.join("home/alice").is_symlink());
        assert_eq!(std::fs::read_link(prefix.join("home/alice/work")).unwrap(), host_user.join("work"));
        assert!(prefix.join("home/alice/scratch").symlink_metadata().is_err(), "dir containing prefix must be skipped");
        assert!(prefix.join("home/alice/prefix_alias").symlink_metadata().is_err(), "symlink to prefix must be skipped");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn root_links_cmd_heals_stale_home_symlink() {
        let d = std::env::temp_dir().join(format!("x86sim-boot-heal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (view, guest) = (d.join("SystemRoot"), d.join("guest"));
        std::fs::create_dir_all(view.join("home/alice/work")).unwrap();
        std::fs::create_dir_all(view.join("srv")).unwrap();
        std::fs::create_dir_all(&guest).unwrap();
        // Legacy PR #258 symlinked <prefix>/home -> <view>/home.
        std::os::unix::fs::symlink(view.join("home"), guest.join("home")).unwrap();

        run_root_links(&view, &guest, Some(Path::new("/home/alice")), Some(&guest));

        assert!(guest.join("home").is_dir() && !guest.join("home").is_symlink());
        assert!(guest.join("home/alice").is_dir() && !guest.join("home/alice").is_symlink());
        assert_eq!(std::fs::read_link(guest.join("home/alice/work")).unwrap(), view.join("home/alice/work"));
        assert_eq!(std::fs::read_link(guest.join("srv")).unwrap(), view.join("srv"));

        // Also heals literal /Volumes/SystemRoot/home stale symlinks; non-matching custom symlinks stay untouched.
        std::fs::remove_dir_all(guest.join("home")).unwrap();
        std::os::unix::fs::symlink("/Volumes/SystemRoot/home", guest.join("home")).unwrap();
        run_root_links(&view, &guest, Some(Path::new("/home/alice")), Some(&guest));
        assert!(guest.join("home").is_dir() && !guest.join("home").is_symlink());
        assert_eq!(std::fs::read_link(guest.join("home/alice/work")).unwrap(), view.join("home/alice/work"));

        std::fs::remove_dir_all(guest.join("home")).unwrap();
        std::os::unix::fs::symlink("/custom/home", guest.join("home")).unwrap();
        run_root_links(&view, &guest, Some(Path::new("/home/alice")), Some(&guest));
        assert_eq!(std::fs::read_link(guest.join("home")).unwrap(), Path::new("/custom/home"));

        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn cmdfile_links_roots_before_simhost() {
        let d = std::env::temp_dir().join(format!("x86sim-cmdfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (root, dev, st, prefix, runtime) = (d.join("root"), d.join("dev"), d.join("st"), d.join("prefix"), d.join("rt"));
        std::fs::create_dir_all(&st).unwrap();
        let boot = Boot {
            cfg: Cfg { all: HashMap::new(), env: BTreeMap::new() },
            d: Dirs { root: root.clone(), dev: dev.clone(), st: st.clone(), prefix },
            runtime,
            platform: "ios",
            build: "24B8117".into(),
            hostdir: "arm64".into(),
            secs: 90,
            keep: false,
        };
        let cmdfile = boot.write_cmdfile(&root, &dev, &st, &[], "").unwrap();
        let body = std::fs::read_to_string(cmdfile).unwrap();
        let link_pos = body.find(&boot.root_links()).expect("root links snippet missing");
        let exec_pos = body.find("exec \"/Volumes/SystemRoot").expect("simhost exec missing");
        assert!(link_pos < exec_pos);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
