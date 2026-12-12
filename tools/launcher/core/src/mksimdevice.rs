//! A device's data dir and launchd setup for launchd_sim, laid out as CoreSimulator makes them on a Mac
//! (research/macref/launchd_bootstrap.xml): LaunchDaemons, its LaunchAngels dir, capabilities.plist,
//! launchd_bootstrap.plist and sim.env. Run at every boot and by device create / erase / clone / restore / the pool.
use crate::devlife::realpath;
use crate::rundir::DARLING_VIEW as DV;
use anyhow::{Context, Result};
use indexmap::IndexMap;
use plist::{Dictionary, Value};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// Jobs that stay eager (RunAtLoad / KeepAlive as Apple ships them); others with MachServices start at first lookup.
/// sleepd: cold-boot stability; Pineboard / Carousel / SurfBoard / vhmdd / wakeboardd / RealityEnvironment: the
/// other platforms' home screens; sharingd: its share-extension cache (on demand the first share sheet had no app row).
#[rustfmt::skip]
const EAGER: [&str; 15] = [
    "com.apple.SpringBoard", "com.apple.backboardd", "com.apple.runningboardd", "com.apple.configd_sim", "com.apple.syslogd",
    "com.apple.UserEventAgent-System", "com.apple.distnoted.xpc.daemon", "com.apple.sleepd", "com.apple.Pineboard",
    "com.apple.Carousel", "com.apple.SurfBoard", "com.apple.vhmdd", "com.apple.wakeboardd", "com.apple.RealityEnvironment",
    "com.apple.sharingd",
];

/// XPC activities no code registers any more (iOS 27.2): libxpc held a transaction for them and searchd stayed dirty
const STALE_ACTIVITIES: [(&str, &[&str]); 1] = [("com.apple.searchd", &["com.apple.searchd.loadtrial", "com.apple.searchd.defrag", "com.apple.searchd.sendmlfeedback"])];

/// dyld_sim finds the simulator root by this part of its path (every runtime's shape on a Mac)
const SIMRUNTIME_ROOT: &str = "simruntime/Contents/Resources/RuntimeRoot";

/// The environment the options are read from (X86SIM_* variables), in order: also the shape of sim.env
#[derive(Clone, Default)]
pub struct Env(IndexMap<String, String>);

impl Env {
    pub fn process() -> Env {
        Env(std::env::vars().collect())
    }

    pub fn of<'a>(vars: impl IntoIterator<Item = (&'a String, &'a String)>) -> Env {
        Env(vars.into_iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }

    pub fn set(mut self, k: &str, v: impl AsRef<std::ffi::OsStr>) -> Env {
        self.put(k, v.as_ref().to_string_lossy().into_owned());
        self
    }

    pub fn unset(mut self, k: &str) -> Env {
        self.0.shift_remove(k);
        self
    }

    fn put(&mut self, k: &str, v: String) {
        self.0.insert(k.into(), v);
    }

    fn get(&self, k: &str) -> Option<&str> {
        self.0.get(k).map(String::as_str)
    }

    /// set and not empty
    fn val(&self, k: &str) -> Option<&str> {
        self.get(k).filter(|v| !v.is_empty())
    }

    fn is(&self, k: &str, v: &str) -> bool {
        self.get(k) == Some(v)
    }

    fn list(&self, k: &str, sep: char) -> Vec<&str> {
        self.get(k).map(|s| s.split(sep).collect()).unwrap_or_default()
    }

    fn dict(&self) -> Dictionary {
        self.0.iter().map(|(k, v)| (k.clone(), Value::from(v.as_str()))).collect()
    }

    /// X86SIM_RUNTIME and X86SIM_STATE as cli/lib/config.sh settles them (environment > x86sim.env > default)
    fn config(&self) -> Result<(PathBuf, PathBuf)> {
        if let (Some(r), Some(s)) = (self.get("X86SIM_RUNTIME"), self.get("X86SIM_STATE")) {
            return Ok((r.into(), s.into()));
        }
        let cfg = crate::config::load_with(Some(&self.0.clone().into_iter().collect()));
        let (r, st) = cfg.get("X86SIM_RUNTIME").zip(cfg.get("X86SIM_STATE")).context("cli/lib/config.sh gave no X86SIM_RUNTIME")?;
        Ok((r.into(), st.into()))
    }
}

/// Linux path as the simulator sees it
fn dv(p: impl AsRef<Path>) -> String {
    format!("{DV}{}", p.as_ref().display())
}

/// A plist written as XML with its keys sorted at every level (as the devices' tools always wrote them)
pub fn write_xml(path: &Path, v: impl Into<Value>) -> Result<()> {
    let mut v = v.into();
    sort_keys(&mut v);
    let mut b = vec![];
    v.to_writer_xml(&mut b)?;
    b.push(b'\n');
    std::fs::write(path, b).with_context(|| path.display().to_string())
}

pub fn write_binary(path: &Path, v: impl Into<Value>) -> Result<()> {
    let mut v = v.into();
    sort_keys(&mut v);
    v.to_file_binary(path).with_context(|| path.display().to_string())
}

fn sort_keys(v: &mut Value) {
    match v {
        Value::Dictionary(d) => {
            d.sort_keys();
            d.values_mut().for_each(sort_keys);
        }
        Value::Array(a) => a.iter_mut().for_each(sort_keys),
        _ => {}
    }
}

pub fn read_dict(path: &Path) -> Option<Dictionary> {
    Value::from_file(path).ok()?.into_dictionary()
}

fn dict<const N: usize>(kv: [(&str, Value); N]) -> Dictionary {
    kv.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// A value's truth as the plist's reader takes it (Enabled = 1 or YES)
fn truthy(v: &Value) -> bool {
    match v {
        Value::Boolean(b) => *b,
        Value::Integer(i) => i.as_signed() != Some(0),
        Value::Real(f) => *f != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Dictionary(d) => !d.is_empty(),
        _ => true,
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Platform {
    Ios,
    Tvos,
    Watchos,
    Xros,
}

impl Platform {
    /// The runtime's platform, from its SystemVersion.plist ProductName
    pub fn of_runtime(rt: &Path) -> Platform {
        match system_version(rt, "ProductName").as_deref() {
            Some("Apple TVOS") => Platform::Tvos,
            Some("Watch OS") => Platform::Watchos,
            Some("xrOS" | "visionOS") => Platform::Xros,
            _ => Platform::Ios,
        }
    }

    pub fn key(self) -> &'static str {
        ["ios", "tvos", "watchos", "xros"][self as usize]
    }

    /// The name in SIMULATOR_VERSION_INFO, as CoreSimulator writes it
    fn version_name(self) -> &'static str {
        ["iOS", "tvOS", "watchOS", "xrOS"][self as usize]
    }
}

fn system_version(rt: &Path, k: &str) -> Option<String> {
    read_dict(&rt.join("System/Library/CoreServices/SystemVersion.plist"))?.get(k)?.as_string().map(String::from)
}

/// A model's device type (cli/lib/devicetypes-a64.json, from Xcode's device types) with the runtime's version
#[derive(serde::Deserialize)]
struct DevType {
    model: String,
    class: String,
    w: String,
    h: String,
    scale: String,
    pitch: String,
    suffix: String,
    json: String,
    #[serde(default)]
    platform: String,
}

fn device_type(root: &Path, dev: &Path) -> Result<DevType> {
    let model = std::fs::read_to_string(dev.join("model")).map(|s| s.trim().to_string()).unwrap_or_else(|_| "iPhone 17".into());
    let mut types: HashMap<String, DevType> = serde_json::from_slice(&std::fs::read(root.join("cli/lib/devicetypes-a64.json"))?)?;
    let mut dt = types.remove(&model).with_context(|| format!("unknown model {model:?}"))?;
    // fidelity "fast": a 3x model's screen at 2x (the same points in 4/9 of the pixels, as Apple's "at 1080p" types)
    if std::fs::read_to_string(dev.join("fidelity")).is_ok_and(|f| f.trim() == "fast") && dt.scale.parse::<f64>().ok() == Some(3.0) {
        let two_thirds = |s: &str| (s.parse::<i64>().unwrap_or(0) * 2 / 3).to_string();
        (dt.w, dt.h) = (two_thirds(&dt.w), two_thirds(&dt.h));
        dt.scale = "2.000000".into();
        dt.pitch = format!("{:.6}", dt.pitch.parse::<f64>().unwrap_or(0.0) * 2.0 / 3.0);
    }
    Ok(dt)
}

/// launchd's {"#IfFeatureFlagEnabled": flag, "#Then": a, "#Else": b} values (also #IfFeatureFlagDisabled, #IfVariant
/// and the merged form among ordinary keys) resolved with the runtime's FeatureFlags, as the code in the simulator
/// sees them: launchd_sim judged them by the host's (none: off) and rejects #IfFeatureFlagDisabled / #IfVariant
struct Flags<'a> {
    runtime: &'a Path,
    data: &'a Path,
    domains: HashMap<(bool, String), Option<Dictionary>>,
}

const CONDS: [&str; 3] = ["#IfFeatureFlagEnabled", "#IfFeatureFlagDisabled", "#IfVariant"];

impl Flags<'_> {
    /// "Domain/flag": the device's override, else the runtime's Enabled, else on when FeatureComplete
    fn enabled(&mut self, name: &str) -> bool {
        let (dom, flag) = name.split_once('/').unwrap_or((name, ""));
        let (rt, data) = (self.runtime, self.data);
        let mut domain = |device: bool| {
            let dir = if device { data.join("Library/Preferences/FeatureFlags/Domain") } else { rt.join("System/Library/FeatureFlags/Domain") };
            let d = self.domains.entry((device, dom.to_string())).or_insert_with(|| read_dict(&dir.join(format!("{dom}.plist"))));
            d.as_ref()?.get(flag)?.as_dictionary().cloned()
        };
        if let Some(e) = domain(true).and_then(|o| o.get("Enabled").cloned()) {
            return truthy(&e);
        }
        domain(false).is_some_and(|e| e.get("Enabled").map(truthy).unwrap_or_else(|| e.get("DevelopmentPhase").and_then(Value::as_string) == Some("FeatureComplete")))
    }

    fn cond(&mut self, d: &Dictionary) -> bool {
        match (d.get(CONDS[0]).and_then(Value::as_string), d.get(CONDS[1]).and_then(Value::as_string)) {
            (Some(f), _) => self.enabled(f),
            (_, Some(f)) => !self.enabled(f),
            _ => false, // #IfVariant (HasInternalContent, ...): a customer build has none
        }
    }

    fn resolve(&mut self, v: Value) -> Value {
        let conditional = |d: &Dictionary| CONDS.iter().any(|c| d.contains_key(c));
        match v {
            Value::Dictionary(d) if conditional(&d) => {
                let branch = d.get(if self.cond(&d) { "#Then" } else { "#Else" }).cloned().unwrap_or(Value::Boolean(false));
                let rest: Dictionary = d.into_iter().filter(|(k, _)| !k.starts_with('#')).collect();
                if rest.is_empty() {
                    return self.resolve(branch);
                }
                let mut out = self.resolve(Value::Dictionary(rest));
                if let (Some(o), Value::Dictionary(b)) = (out.as_dictionary_mut(), branch) {
                    if let Value::Dictionary(b) = self.resolve(Value::Dictionary(b)) {
                        o.extend(b);
                    }
                }
                out
            }
            Value::Dictionary(d) => Value::Dictionary(
                d.into_iter()
                    .filter_map(|(k, x)| {
                        let cond = x.as_dictionary().is_some_and(conditional);
                        let r = self.resolve(x);
                        // a conditional key whose branch is false ("#Else": false, or no #Else) is left out
                        (!(cond && r == Value::Boolean(false))).then_some((k, r))
                    })
                    .collect(),
            ),
            Value::Array(a) => Value::Array(a.into_iter().map(|x| self.resolve(x)).collect()),
            v => v,
        }
    }
}

/// The recorded Bridge, or x86Sim's own when its files are gone since the boot chose it: Apple's parts replaced by a
/// concurrent download-xcode, the stand-in's build missing from this checkout
fn usable_bridge(b: crate::applesim::Bridge) -> crate::applesim::Bridge {
    use crate::applesim::Bridge;
    match b {
        Bridge::Apple(p) if !p.join("Library/LaunchDaemons/com.apple.CoreSimulator.bridge.plist").is_file() => Bridge::Own,
        Bridge::Standin(p) if !p.is_file() => Bridge::Own,
        b => b,
    }
}

/// x86Sim's stand-in for CoreSimulatorBridge (`program`: host/simbridge's build for the platform) as the job Apple's
/// plist describes (label, KeepAlive) with only the service x86Sim's clients use, host_support
fn standin_bridge(c: &Ctx, program: &Path) -> LaunchJob {
    LaunchJob {
        keep_alive: Some(true),
        mach_services: services(["com.apple.CoreSimulator.host_support"]),
        ..c.job("com.apple.CoreSimulator.bridge", vec![c.program(program)])
    }
}

/// A job argument: a runtime job's label, or `label=program[|arg|...|mach:<service>|env:K=V|load]`, a RunAtLoad job
/// running one of our programs (mach: entries are its MachServices, which make it on demand unless `load`)
enum Job<'a> {
    Runtime(&'a str),
    Ours { label: &'a str, program: &'a str, args: Vec<&'a str>, mach: Vec<&'a str>, env: BTreeMap<&'a str, &'a str>, load: bool },
}

impl<'a> Job<'a> {
    fn parse(s: &'a str) -> Job<'a> {
        let Some((label, spec)) = s.split_once('=') else { return Job::Runtime(s) };
        let mut parts = spec.split('|');
        let program = parts.next().unwrap_or_default();
        let (mut args, mut mach, mut env, mut load) = (vec![], vec![], BTreeMap::new(), false);
        for p in parts {
            if let Some(m) = p.strip_prefix("mach:") {
                mach.push(m);
            } else if let Some(kv) = p.strip_prefix("env:") {
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                env.insert(k, v);
            } else if p == "load" {
                load = true;
            } else {
                args.push(p);
            }
        }
        Job::Ours { label, program, args, mach, env, load }
    }
}

/// A launchd job plist of ours
#[derive(Serialize, Default)]
#[serde(rename_all = "PascalCase")]
struct LaunchJob {
    label: String,
    program_arguments: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_at_load: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keep_alive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    throttle_interval: Option<u32>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    mach_services: BTreeMap<String, bool>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    environment_variables: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    standard_out_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    standard_error_path: Option<String>,
}

impl LaunchJob {
    fn write(&self, daemons: &Path) -> Result<()> {
        write_xml(&daemons.join(format!("{}.plist", self.label)), plist::to_value(self)?)
    }
}

fn services<S: ToString>(names: impl IntoIterator<Item = S>) -> BTreeMap<String, bool> {
    names.into_iter().map(|n| (n.to_string(), true)).collect()
}

fn strings<const N: usize>(kv: [(&str, &str); N]) -> BTreeMap<String, String> {
    kv.into_iter().map(|(k, v)| (k.into(), v.into())).collect()
}

/// Everything one run needs
struct Ctx<'a> {
    env: &'a Env,
    root: PathBuf,
    dev: PathBuf,
    data: PathBuf,
    runtime: PathBuf,
    platform: Platform,
    /// "/.." enough times that xpcproxy_sim's RuntimeRoot + program climbs back to /
    climb: String,
}

impl Ctx<'_> {
    /// The build of one of our in-simulator programs for this platform (host/<name>/... -> host/<name>/arm64[-<os>]/...),
    /// if it exists: dyld_sim loads only Mach-Os built for its own platform
    fn host_path(&self, rel: &str) -> Option<PathBuf> {
        let mut it = rel.splitn(3, '/');
        let (a, b, rest) = (it.next()?, it.next()?, it.next()?);
        let arch = if self.platform == Platform::Ios { "arm64".to_string() } else { format!("arm64-{}", self.platform.key()) };
        Some(self.root.join(a).join(b).join(arch).join(rest)).filter(|p| p.exists())
    }

    fn program(&self, p: &Path) -> String {
        format!("{}{}", self.climb, dv(p))
    }

    fn log(&self, label: &str) -> String {
        dv(self.data.join(format!("var/log/{label}.log")))
    }

    /// One of our jobs running `args`, logging to the device's var/log
    fn job(&self, label: &str, args: Vec<String>) -> LaunchJob {
        let log = Some(self.log(label));
        LaunchJob { label: label.into(), program_arguments: args, standard_out_path: log.clone(), standard_error_path: log, ..Default::default() }
    }
}

/// The device's frame ring as the guest sees it: $SIMFB_RING, else the phone's own ring in the run dir
fn frame_ring(env: &Env, dev: &Path) -> String {
    match env.val("SIMFB_RING") {
        Some(r) => r.into(),
        None => dv(crate::rundir::run_dir().join(crate::rundir::ring_name(&dev.file_name().unwrap_or_default().to_string_lossy()))),
    }
}

/// webinspectord's debugger socket (host path) next to the frame ring (the launcher's rwi.rs looks there)
fn rwi_socket(ring: &str, udid: &str) -> PathBuf {
    Path::new(ring.strip_prefix(DV).unwrap_or(ring)).with_file_name(format!("x86sim-rwi-{udid}.sock"))
}

/// The host's network configuration as a Mac's configd publishes it (keys -> values), for host/netconfig's
/// com.x86sim.host-configd store: the interface of the IPv4 default route with the lowest metric
fn host_network() -> Dictionary {
    let ip = |a: &[&str]| -> Vec<serde_json::Value> {
        let o = std::process::Command::new("ip").arg("-j").args(a).output().map(|o| o.stdout).unwrap_or_default();
        serde_json::from_slice(&o).unwrap_or_default()
    };
    let mut keys = Dictionary::new();
    let route = ip(&["-4", "route", "show", "default"]).into_iter().filter(|r| r["gateway"].is_string()).min_by_key(|r| r["metric"].as_u64().unwrap_or(0));
    let ifname = route.as_ref().and_then(|r| r["dev"].as_str()).map(String::from);
    if let (Some(r), Some(ifn)) = (&route, &ifname) {
        let (mut a4, mut m4, mut a6, mut p6) = (vec![], vec![], vec![], vec![]);
        for a in ip(&["addr", "show", "dev", ifn]).iter().flat_map(|i| i["addr_info"].as_array().cloned().unwrap_or_default()) {
            let (local, len) = (Value::from(a["local"].as_str().unwrap_or_default()), a["prefixlen"].as_u64().unwrap_or(0));
            match a["family"].as_str() {
                Some("inet") => {
                    a4.push(local);
                    m4.push(Value::from(std::net::Ipv4Addr::from(u32::MAX.checked_shl(32 - len as u32).unwrap_or(0)).to_string()));
                }
                Some("inet6") if a["scope"] == "global" => {
                    a6.push(local);
                    p6.push(Value::from(len));
                }
                _ => {}
            }
        }
        let (mut dns, mut search) = (vec![], vec![]);
        for l in std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default().lines() {
            let mut w = l.split_whitespace();
            match w.next() {
                Some("nameserver") => dns.extend(w.next().map(Value::from)),
                Some("search" | "domain") => search.extend(w.map(Value::from)),
                _ => {}
            }
        }
        let sid = uuid5_url(format!("x86sim-net-{ifn}").as_bytes());
        let (svc, st, i) = (format!("Setup:/Network/Service/{sid}"), format!("State:/Network/Service/{sid}"), format!("State:/Network/Interface/{ifn}"));
        let (eth, ifv) = (Value::from("Ethernet"), Value::from(ifn.as_str()));
        let mut sdns = dict([("ServerAddresses", dns.into())]);
        if !search.is_empty() {
            sdns.insert("SearchDomains".into(), search.into());
        }
        let mut set = |k: String, v: Dictionary| keys.insert(k, v.into());
        set("Setup:/Network/Global/IPv4".into(), dict([("ServiceOrder", vec![Value::from(sid.clone())].into())]));
        set(svc.clone(), dict([("UserDefinedName", eth.clone())]));
        set(format!("{svc}/Interface"), dict([("DeviceName", ifv.clone()), ("Hardware", eth.clone()), ("Type", eth.clone()), ("UserDefinedName", eth)]));
        set(format!("{svc}/IPv4"), dict([("ConfigMethod", "DHCP".into())]));
        set(format!("{svc}/IPv6"), dict([("ConfigMethod", "Automatic".into())]));
        set(format!("{svc}/DNS"), Dictionary::new());
        let router = Value::from(r["gateway"].as_str().unwrap_or_default());
        set(format!("{st}/IPv4"), dict([("Addresses", a4.clone().into()), ("SubnetMasks", m4.clone().into()), ("Router", router), ("InterfaceName", ifv.clone())]));
        set(format!("{st}/DNS"), sdns);
        set(format!("{i}/Link"), dict([("Active", true.into())]));
        set(format!("{i}/IPv4"), dict([("Addresses", a4.into()), ("SubnetMasks", m4.into())]));
        if !a6.is_empty() {
            set(format!("{st}/IPv6"), dict([("Addresses", a6.clone().into()), ("PrefixLength", p6.clone().into()), ("InterfaceName", ifv)]));
            set(format!("{i}/IPv6"), dict([("Addresses", a6.into()), ("PrefixLength", p6.into())]));
        }
    }
    // configd's InterfaceNamer times (CFAbsoluteTime): SCNetworkInterfaceCopyAll() waits for *QUIET* forever (Multipeer hung)
    let now = Value::from(format!("{:.6}", crate::services::now() - 978307200.0));
    let namer: Dictionary = ["*START*", "*STACK*", "*QUIET*", "*QUIET&NAMED*"].into_iter().chain(ifname.as_deref()).map(|k| (k.to_string(), now.clone())).collect();
    keys.insert("Plugin:InterfaceNamer".into(), namer.into());
    keys
}

/// CoreSimulator's device UDID: a name-based UUID (v5, URL namespace) of the device's resolved path
pub fn udid(dev: &Path) -> String {
    uuid5_url(dev.as_os_str().as_encoded_bytes())
}

/// uuid5(NAMESPACE_URL, name), upper case
pub fn uuid5_url(name: &[u8]) -> String {
    const URL_NS: [u8; 16] = [0x6b, 0xa7, 0xb8, 0x11, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8];
    let mut h = sha1_smol::Sha1::new();
    h.update(&URL_NS);
    h.update(name);
    let mut b: [u8; 16] = h.digest().bytes()[..16].try_into().unwrap_or_default();
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    let x: String = b.iter().map(|v| format!("{v:02X}")).collect();
    format!("{}-{}-{}-{}-{}", &x[..8], &x[8..12], &x[12..16], &x[16..20], &x[20..])
}

/// A RuntimeRoot that is a plain directory has no ".simruntime/Contents/Resources/RuntimeRoot" in its real path, so
/// dyld_sim strips no root and CFBundle finds no executable for cache-only bundles (accessibility, WebKit: #94). Moves
/// such a directory to where a download puts it and links RuntimeRoot there; paths through RuntimeRoot keep working.
fn runtime_root_shape(runtime: &Path) {
    let real = realpath(runtime);
    if real.to_string_lossy().ends_with(SIMRUNTIME_ROOT) {
        return;
    }
    let rt = real.parent().unwrap_or(Path::new("/")).to_path_buf();
    let bundle = format!("{}.simruntime", rt.file_name().unwrap_or_default().to_string_lossy());
    let rel = Path::new("extracted/Library/Developer/CoreSimulator/Profiles/Runtimes").join(bundle).join("Contents/Resources/RuntimeRoot");
    let dst = rt.join(&rel);
    let warn = |why: &str| eprintln!("  warning: {} {why}: apps will not find the cache's accessibility bundles or WebKit (dyld_sim looks for {SIMRUNTIME_ROOT})", real.display());
    if real.file_name().is_none_or(|n| n != "RuntimeRoot") || dst.symlink_metadata().is_ok() {
        return warn("is not in a .simruntime bundle");
    }
    let moved = std::fs::create_dir_all(dst.parent().unwrap_or(&rt)).and_then(|_| std::fs::rename(&real, &dst)).and_then(|_| std::os::unix::fs::symlink(&rel, &real));
    match moved {
        Ok(()) => eprintln!("  runtime root moved into {} (dyld_sim needs a .simruntime bundle path)", rel.display()),
        Err(e) => warn(&format!("could not be moved into a .simruntime bundle ({e})")),
    }
}

/// Copies what `from` has into `to`, leaving files `to` already has (contents, mode and times, as the runtime has them)
fn copy_missing(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)?.flatten() {
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if e.file_type()?.is_dir() {
            copy_missing(&src, &dst)?;
        } else if dst.symlink_metadata().is_err() {
            std::fs::copy(&src, &dst)?;
            let md = std::fs::metadata(&src)?;
            std::fs::File::options().write(true).open(&dst)?.set_times(std::fs::FileTimes::new().set_accessed(md.accessed()?).set_modified(md.modified()?))?;
        }
    }
    Ok(())
}

/// The device's language and region (AppleLanguages + AppleLocale, which CoreSimulator writes into a new device), from
/// the Linux locale: without them the locale was en_001 and region-dependent API failed
fn locale(env: &Env) -> String {
    let loc = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|k| env.val(k)).unwrap_or("");
    let loc = loc.split(['.', '@']).next().unwrap_or("");
    let ok = loc.split_once('_').is_some_and(|(l, r)| (2..=3).contains(&l.len()) && l.bytes().all(|c| c.is_ascii_lowercase()) && r.len() == 2 && r.bytes().all(|c| c.is_ascii_uppercase()));
    if ok {
        loc.into()
    } else {
        "en_US".into()
    }
}

/// The data dir's first-boot contents and per-boot fixes (sample content, Siri's language, the device's locale)
fn prepare_data(c: &Ctx) -> Result<()> {
    let data = &c.data;
    // var/db/com.apple.dt.automationmode: Automation Mode's state (without it UI tests on a watch lost the app)
    for d in ["tmp", "var/run", "var/db", "var/log", "Library/Preferences", "Library/Logs", "Library/Application Support/Simulator", "Library/LaunchDaemons", "var/db/com.apple.dt.automationmode"] {
        std::fs::create_dir_all(data.join(d))?;
    }
    std::fs::OpenOptions::new().create(true).append(true).open(data.join("var/run/memory_warning_simulation"))?;
    // the runtime's sample content (photos, contacts) into a new or erased device; the marker keeps deleted ones gone
    let sample = realpath(&c.runtime).join("../SampleContent");
    let marker = data.join("Library/.x86sim-samplecontent");
    if sample.is_dir() && !marker.exists() {
        if !data.join("Media/PhotoData/Photos.sqlite").exists() && !data.join("Library/AddressBook/AddressBook.sqlitedb").exists() {
            copy_missing(&sample, data)?;
        }
        std::fs::File::create(&marker)?;
    }
    // tvOS / watchOS run no photos daemon to make it, and the watch's Photos face threw on the missing folder
    if c.platform != Platform::Ios {
        std::fs::create_dir_all(data.join("Media/PhotoData"))?;
    }
    // Siri's session language (assistantd sets it on a Mac): without it AFPreferences recomputed it in a loop
    let ap = data.join("Library/Preferences/com.apple.assistant.backedup.plist");
    let mut prefs = read_dict(&ap).unwrap_or_default();
    if !prefs.contains_key("Session Language") {
        prefs.insert("Session Language".into(), "en-US".into());
        write_binary(&ap, prefs)?;
    }
    let gp = data.join("Library/Preferences/.GlobalPreferences.plist");
    let prefs = match Value::from_file(&gp) {
        Ok(v) => v.into_dictionary(),
        Err(e) if e.as_io().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => Some(Dictionary::new()),
        Err(_) => None, // unreadable: left alone
    };
    if let Some(mut prefs) = prefs.filter(|p| !p.contains_key("AppleLanguages") || !p.contains_key("AppleLocale")) {
        let loc = locale(c.env);
        if !prefs.contains_key("AppleLanguages") {
            prefs.insert("AppleLanguages".into(), Value::Array(vec![loc.replace('_', "-").into()]));
        }
        if !prefs.contains_key("AppleLocale") {
            prefs.insert("AppleLocale".into(), loc.into());
        }
        write_binary(&gp, prefs)?;
    }
    Ok(())
}

/// A job's EnvironmentVariables, made when it has none
fn env_vars(p: &mut Dictionary) -> Option<&mut Dictionary> {
    if !p.contains_key("EnvironmentVariables") {
        p.insert("EnvironmentVariables".into(), Dictionary::new().into());
    }
    p.get_mut("EnvironmentVariables")?.as_dictionary_mut()
}

/// A runtime job's plist as this device runs it
fn runtime_job(c: &Ctx, flags: &mut Flags, job: &str, angels: &Path, udid: &str, ring: &str) -> Result<()> {
    let rt = &c.runtime;
    // the system's jobs, the developer ones (testmanagerd), the paired-watch ones (enabled as CoreSimulator does), angels
    let found = ["System/Library/LaunchDaemons", "Developer/Library/LaunchDaemons", "System/Library/NanoLaunchDaemons", "System/Library/NanoLaunchDaemonsAltAccount"]
        .into_iter()
        .map(|d| rt.join(d).join(format!("{job}.plist")))
        .find(|p| p.exists());
    let (src, dst) = match found {
        Some(p) => (p, c.dev.join("LaunchDaemons")),
        None => (rt.join(format!("System/Library/LaunchAngels/{job}.plist")), angels.to_path_buf()),
    };
    if !src.exists() {
        anyhow::bail!("job {job}: the runtime has no plist for it ({})", rt.display());
    }
    let mut v = Value::from_file(&src).with_context(|| format!("job {job}: {}", src.display()))?;
    if !c.env.list("X86SIM_FF_SKIP", ',').contains(&job) {
        v = flags.resolve(v);
    }
    let p = v.as_dictionary_mut().with_context(|| format!("{}: not a dictionary", src.display()))?;
    if src.to_string_lossy().contains("/NanoLaunchDaemons") {
        p.remove("Disabled");
    }
    // launchd_sim's system domain never leaves bootstrap mode here: system-only jobs go into the user domain
    if p.get("LimitLoadToSessionType").and_then(Value::as_string) == Some("System") {
        p.remove("LimitLoadToSessionType");
    }
    // slim by default: jobs with MachServices start at their first lookup, not at boot (~100 MB each), except EAGER
    // (X86SIM_EAGER=1: all as Apple ships them; X86SIM_EAGER_JOBS: more)
    let eager = EAGER.contains(&job) || c.env.list("X86SIM_EAGER_JOBS", ',').contains(&job);
    if !c.env.is("X86SIM_EAGER", "1") && !eager && p.get("MachServices").is_some_and(truthy) {
        p.remove("RunAtLoad");
        let ka = p.get("KeepAlive");
        if ka == Some(&Value::Boolean(true)) || ka.and_then(Value::as_dictionary).is_some_and(|d| d.contains_key("SuccessfulExit")) {
            p.remove("KeepAlive");
        }
    }
    // X86SIM_DELAY_SB=1: SpringBoard not at load (the caller kickstarts it after backboardd)
    if job == "com.apple.SpringBoard" && c.env.is("X86SIM_DELAY_SB", "1") {
        p.remove("RunAtLoad");
    }
    let mut envs: Vec<(String, String)> = vec![];
    if c.env.is("X86SIM_JOBLOG", "1") {
        p.insert("StandardOutPath".into(), c.log(job).into());
        p.insert("StandardErrorPath".into(), c.log(job).into());
        // os_log DT mode unless X86SIM_NODT lists the job or "all" ("-label": kept); X86SIM_OS_LOG=off: os_log off
        let nodt = c.env.list("X86SIM_NODT", ',');
        if nodt.contains(&format!("-{job}").as_str()) || (!nodt.contains(&job) && !nodt.contains(&"all")) {
            envs.push(("OS_ACTIVITY_DT_MODE".into(), "1".into()));
        } else if c.env.is("X86SIM_OS_LOG", "off") {
            envs.push(("OS_ACTIVITY_MODE".into(), "disable".into()));
        }
    }
    // X86SIM_ASSISTANTD=dictation: the old slim assistantd (experiments; it turns features off)
    if job == "com.apple.assistantd" && c.env.is("X86SIM_ASSISTANTD", "dictation") {
        p.remove("LaunchEvents");
        let keep: Vec<&str> = c.env.get("X86SIM_ASSISTANTD_MACH").unwrap_or("com.apple.assistant.dictation").split(',').collect();
        let mach: Dictionary =
            p.get("MachServices").and_then(Value::as_dictionary).into_iter().flat_map(|d| d.keys()).filter(|k| keep.contains(&k.as_str())).map(|k| (k.clone(), Value::Boolean(true))).collect();
        p.insert("MachServices".into(), mach.into());
    }
    for (_, acts) in STALE_ACTIVITIES.iter().filter(|(l, _)| *l == job) {
        if let Some(a) = p.get_mut("LaunchEvents").and_then(Value::as_dictionary_mut).and_then(|d| d.get_mut("com.apple.xpc.activity")).and_then(Value::as_dictionary_mut) {
            acts.iter().for_each(|x| drop(a.remove(x)));
        }
    }
    // webinspectord: no Sockets (Darling truncates launchd_sim's long socket paths); libsimshim binds X86SIM_RWI_SOCKET
    if job == "com.apple.webinspectord" {
        p.remove("Sockets");
        envs.push(("X86SIM_RWI_SOCKET".into(), dv(rwi_socket(ring, udid))));
    }
    // X86SIM_JOBENV="label:K=V;label:K=V": extra environment for runtime jobs (experiments)
    for kv in c.env.list("X86SIM_JOBENV", ';') {
        if let Some((k, v)) = kv.split_once(':').filter(|(l, _)| *l == job).and_then(|(_, e)| e.split_once('=')) {
            envs.push((k.into(), v.into()));
        }
    }
    if !envs.is_empty() {
        if let Some(e) = env_vars(p) {
            e.extend(envs.into_iter().map(|(k, v)| (k, v.into())));
        }
    }
    write_xml(&dst.join(format!("{job}.plist")), v)
}

/// The device's own folder of angels inside its runtime's LaunchAngels: `.x86sim-<device folder>`
pub fn angels_dir(runtime: &Path, dev: &Path) -> PathBuf {
    realpath(&runtime.join("System/Library/LaunchAngels")).join(format!("{ANGELS_PREFIX}{}", realpath(dev).file_name().unwrap_or_default().to_string_lossy()))
}

/// [`angels_dir`]'s name before the device folder
pub const ANGELS_PREFIX: &str = ".x86sim-";

/// Makes or refreshes `dev` with these jobs; returns its UDID. `dev` must be a device already (crate::sim::is_device:
/// device create, clone, the pool and saved restore make the folder): a boot of a missing one made a skeleton device.
pub fn make(dev: &Path, jobs: &[String], env: &Env) -> Result<String> {
    if !crate::sim::is_device(dev) {
        return Err(crate::sim::no_device(dev));
    }
    let root = crate::aot::repo_root();
    // resolved, as the boot resolves A64_DEVICE: the UDID comes from this path
    let dev = realpath(dev);
    let (runtime, state) = env.config()?;
    runtime_root_shape(&runtime);
    // once per runtime (a boot reads the marker): executables for the frameworks whose XPC services must resolve (#279)
    crate::cachefw::ensure_or_warn(&runtime, &crate::aot::scratch());
    let platform = Platform::of_runtime(&runtime);
    let udid = udid(&dev);
    let data = dev.join("data");
    let climb = "/..".repeat(dv(realpath(&runtime)).trim_matches('/').split('/').count());
    let c = Ctx { env, root: root.clone(), dev: dev.clone(), data: data.clone(), runtime: runtime.clone(), platform, climb };
    prepare_data(&c)?;

    let daemons = dev.join("LaunchDaemons");
    let _ = std::fs::remove_dir_all(&daemons);
    std::fs::create_dir_all(&daemons)?;
    // angels (UI services such as PosterBoard) in the device's own dir of the runtime's real LaunchAngels: launchd_sim
    // makes a job an angel only under <SimulatorRuntimeRoot>/System/Library/LaunchAngels/ (else Siri's scene asserted)
    let _ = std::fs::remove_dir_all(dev.join("LaunchAngels"));
    let angels = angels_dir(&runtime, &dev);
    let _ = std::fs::remove_dir_all(&angels);
    std::fs::create_dir_all(&angels)?;
    let ring = frame_ring(env, &dev);
    // simctl's app commands: Apple's CoreSimulatorBridge or x86Sim's own in host/openurl (applesim::bridge), as the boot
    // chose it (BRIDGE_USE: the parts may have changed since its check), else decided here (device create, ...). Apple's
    // parts gone in between (a concurrent download-xcode replacing them): x86Sim's own, so the phone still has them
    let bridge = env.get(crate::applesim::BRIDGE_USE).and_then(crate::applesim::Bridge::parse)
        .unwrap_or_else(|| crate::applesim::bridge(platform.key(), env.get("X86SIM_BRIDGE").unwrap_or_default()));
    let bridge = usable_bridge(bridge);
    let mut flags = Flags { runtime: &runtime, data: &data, domains: HashMap::new() };
    for job in jobs {
        match Job::parse(job) {
            Job::Runtime(label) => runtime_job(&c, &mut flags, label, &angels, &udid, &ring)?,
            Job::Ours { label, program, args, mach, env: mut envs, load } => LaunchJob {
                run_at_load: Some(load || mach.is_empty()),
                // X86SIM_KEEPALIVE=1: respawn every 10 s (to attach debuggers)
                keep_alive: Some(env.is("X86SIM_KEEPALIVE", "1")),
                throttle_interval: Some(10),
                mach_services: services(mach),
                // host/openurl serves the app commands through the Bridge chosen above (X86SIM_BRIDGE=apple|own|none)
                environment_variables: {
                    if label == "com.x86sim.openurl" {
                        envs.insert("X86SIM_BRIDGE", bridge.job_mode());
                    }
                    envs.into_iter().map(|(k, v)| (k.into(), v.into())).collect()
                },
                ..c.job(label, std::iter::once(c.program(&std::path::absolute(program)?)).chain(args.iter().map(|a| a.to_string())).collect())
            }
            .write(&daemons)?,
        }
    }

    // Apple's CoreSimulatorBridge (the user's Xcode.xip) as the device's job, as CoreSimulator adds it: simctl's launch,
    // install, openurl talk to its host_support. Without it (not set up, X86SIM_BRIDGE=own or 0) host/openurl serves
    // them with x86Sim's own code; X86SIM_BRIDGE=standin runs x86Sim's own stand-in (host/simbridge) as that job,
    // answering the same host_support.
    if let crate::applesim::Bridge::Standin(program) = &bridge {
        standin_bridge(&c, program).write(&daemons)?;
    }
    if let crate::applesim::Bridge::Apple(pdir) = &bridge {
        let mut v = Value::from_file(pdir.join("Library/LaunchDaemons/com.apple.CoreSimulator.bridge.plist"))?;
        if let Some(p) = v.as_dictionary_mut() {
            if let Some(a) = p.get_mut("ProgramArguments").and_then(Value::as_array_mut).and_then(|a| a.first_mut()) {
                *a = c.program(&pdir.join("usr/libexec/CoreSimulatorBridge")).into();
            }
            if let Some(e) = env_vars(p) {
                e.insert("DYLD_FRAMEWORK_PATH".into(), dv(pdir.join("Library/PrivateFrameworks")).into());
            }
            p.insert("StandardOutPath".into(), c.log("com.apple.CoreSimulator.bridge").into());
            p.insert("StandardErrorPath".into(), c.log("com.apple.CoreSimulator.bridge").into());
        }
        write_xml(&daemons.join("com.apple.CoreSimulator.bridge.plist"), v)?;
    }

    // the device type's capabilities (cli/lib/devicetype-<model>.json) as a plist for MobileGestalt
    let dt = device_type(&root, &dev)?;
    let caps_path = dev.join("capabilities.plist");
    let mut caps: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join("cli/lib").join(&dt.json))?)?;
    let disp = fit_display(&mut caps, &dt);
    // no always-on display: SimFramebuffer shows every frame as drawn, so the flipbook showed clocks minutes ahead
    if !env.is("X86SIM_ALWAYS_ON", "1") {
        if let Some(v) = caps.pointer_mut("/capabilities/always-on-time") {
            *v = false.into();
        }
    }
    write_xml(&caps_path, plist::to_value(&caps)?)?;

    // the host's configd for configd_sim's SimulatorSupport plugin: a second configd_sim without plugins under its name
    let mut hostcfg = c.job("com.x86sim.host-configd", vec!["/usr/libexec/configd_sim".into(), "-b".into()]);
    hostcfg.mach_services = services(["com.apple.SystemConfiguration.configd"]);
    hostcfg.environment_variables = strings([("SCD_SERVER", "com.apple.SystemConfiguration.configd")]);
    if env.is("X86SIM_JOBLOG", "1") {
        hostcfg.environment_variables.insert("OS_ACTIVITY_DT_MODE".into(), "1".into());
    } else {
        (hostcfg.standard_out_path, hostcfg.standard_error_path) = (None, None);
    }
    hostcfg.write(&daemons)?;

    // the host's network configuration (host_network) into that store, mirrored by SimulatorSupport (X86SIM_NETCONFIG=0: off)
    if let Some(netconfig) = c.host_path("host/netconfig/netconfig").filter(|_| !env.is("X86SIM_NETCONFIG", "0")) {
        let hostnet = data.join("var/run/x86sim-hostnet.plist");
        let _ = write_xml(&hostnet, host_network());
        LaunchJob {
            environment_variables: strings([("X86SIM_HOST_STORE", "1"), ("OS_ACTIVITY_MODE", "disable")]),
            run_at_load: Some(true),
            ..c.job("com.x86sim.netconfig", vec![c.program(&netconfig), dv(&hostnet)])
        }
        .write(&daemons)?;
    }

    // the Metal stand-in (host/metalhostd, serving on mtlvk). X86SIM_METAL=1: for the test client mtlprobe;
    // name,name: those processes (plus iconservicesagent, whose CoreUI needs a device); all: every process
    let metal = env.get("X86SIM_METAL").unwrap_or("");
    let metal_all = metal.split(',').any(|m| m == "all");
    if let Some(mhd) = c.host_path("host/metalhostd/metalhostd").filter(|_| !metal.is_empty() && metal != "0") {
        let mut procs: Vec<&str> = if metal == "1" { vec!["mtlprobe"] } else { metal.split(',').filter(|p| !p.is_empty() && *p != "all").collect() };
        if metal != "1" && !metal_all && !procs.contains(&"iconservicesagent") {
            procs.push("iconservicesagent");
        }
        let mut names: Vec<String> = procs.iter().map(|p| format!("com.apple.metal.simulator.{p}")).collect();
        if metal_all {
            names.push("com.apple.metal.simulator".into());
        }
        let mtlvk = env.val("X86SIM_MTLVK_SOCKET").map(String::from).unwrap_or_else(|| state.join("mtlvk.sock").display().to_string());
        let mut menv = strings([("X86SIM_METAL_NAMES", &names.join(",")), ("OS_ACTIVITY_MODE", "disable"), ("X86SIM_MTLVK_SOCKET", &mtlvk)]);
        menv.extend(["X86SIM_VKMTL_LOG", "X86SIM_VKMTL_DUMP", "X86SIM_METAL_PROFILE"].into_iter().filter_map(|k| Some((k.to_string(), env.val(k)?.to_string()))));
        // RunAtLoad: started on demand under the JIT, CoreAnimation could time out waiting for it
        LaunchJob { mach_services: services(&names), environment_variables: menv, run_at_load: Some(true), keep_alive: Some(true), ..c.job("com.x86sim.metalhostd", vec![c.program(&mhd)]) }
            .write(&daemons)?;
    }

    // cross-process IOSurfaces (host/iosurfaced serves com.apple.IOSurface.Remote); X86SIM_IOSURFACE=0: per process
    let iosurfaced = c.host_path("host/iosurfaced/iosurfaced").filter(|_| !matches!(env.get("X86SIM_IOSURFACE").unwrap_or("1"), "" | "0"));
    if let Some(isd) = &iosurfaced {
        let mut ienv = strings([("OS_ACTIVITY_MODE", "disable")]);
        if env.val("X86SIM_IOSURFACE_LOG").is_some() {
            ienv.insert("X86SIM_IOSURFACE_LOG".into(), "1".into());
        }
        LaunchJob { mach_services: services(["com.apple.IOSurface.Remote"]), environment_variables: ienv, keep_alive: Some(true), ..c.job("com.x86sim.iosurfaced", vec![c.program(isd)]) }
            .write(&daemons)?;
    }

    // X86SIM_BOOTSTRAP_SYSTEM=1: experimental job asking launchd_sim to bootstrap the system domain
    if env.is("X86SIM_BOOTSTRAP_SYSTEM", "1") {
        let args = ["/bin/launchctl", "bootstrap", "system"].map(String::from).into_iter().chain([dv(&daemons)]).collect();
        LaunchJob { run_at_load: Some(true), ..c.job("com.x86sim.bootstrap-system", args) }.write(&daemons)?;
    }

    // CoreSimulator's audio settings and devices (SIMULATOR_AUDIO_SETTINGS_PATH / _DEVICES_PLIST_PATH, values as
    // Apple's 27.2 simulator writes them): the ringer and volume the device had, the UIDs CoreSimulator gives
    let uids = dict([("sim_input_device_uid", "__sim__hostUseSystemDefaultDeviceUID".into()), ("sim_output_device_uid", "BuiltInSpeakerDevice".into())]);
    let audio_devices = data.join("var/run/com.apple.coresimulator.audio.plist");
    let mut ad = uids.clone();
    ad.extend(dict([("useHostDefaultInputDevice", true.into()), ("useHostDefaultOutputDevice", true.into())]));
    write_xml(&audio_devices, ad)?;
    let audio_settings = data.join("var/run/simulatoraudio/audiosettings.plist");
    let mut settings = dict([("sim_ringer_state", 1.into()), ("sim_volume", 60.into())]);
    settings.extend(read_dict(&audio_settings).unwrap_or_default());
    settings.extend(uids);
    std::fs::create_dir_all(audio_settings.parent().unwrap_or(&data))?;
    write_xml(&audio_settings, settings)?;

    let host = |rel: &str| c.host_path(rel).map(dv);
    let rt = dv(realpath(&runtime));
    let home = dv(&data);
    let audio_socket = env.val("X86SIM_AUDIO_SOCKET").map(String::from).unwrap_or_else(|| state.join("simaudio.sock").display().to_string());
    // libsimshim (stand-ins for host services), libsimaudio (the audio devices), X86SIM_INSERT (diagnostics)
    let insert: Vec<String> = [host("host/simshim/compat/libsimshim.dylib"), host("host/simaudio/libsimaudio.dylib")]
        .into_iter()
        .flatten()
        .chain(env.list("X86SIM_INSERT", ':').into_iter().filter(|p| !p.is_empty()).map(|p| dv(std::path::absolute(p).unwrap_or_else(|_| p.into()))))
        .collect();
    let mut child =
        Env::default().set("SIMULATOR_AUDIO_SETTINGS_PATH", dv(&audio_settings)).set("SIMULATOR_AUDIO_DEVICES_PLIST_PATH", dv(&audio_devices)).set("DYLD_INSERT_LIBRARIES", insert.join(":"));
    // simax (the accessibility reader for agents) and simnet (network capture), dlopened by libsimshim
    for (k, lib) in [("X86SIM_AX_DYLIB", "host/simax/libsimax.dylib"), ("X86SIM_NET_DYLIB", "host/simnet/libsimnet.dylib")] {
        if let Some(p) = host(lib) {
            child.put(k, p);
        }
    }
    let fw = format!("{rt}/System/Library/Frameworks");
    for (k, v) in [
        ("X86SIM_NET_DIR", &dv(data.join("x86sim-net"))),
        ("CFFIXED_USER_HOME", &home),
        ("HOME", &home),
        ("TMPDIR", &format!("{home}/tmp/")),
        ("DYLD_FALLBACK_FRAMEWORK_PATH", &fw),
        ("DYLD_FALLBACK_LIBRARY_PATH", &format!("{rt}/usr/lib")),
    ] {
        child.put(k, v.clone());
    }
    let mut sim = child.clone();
    for (k, v) in [("DYLD_ROOT_PATH", &rt), ("IPHONE_SIMULATOR_ROOT", &rt), ("SIMULATOR_ROOT", &rt), ("IPHONE_SHARED_RESOURCES_DIRECTORY", &home), ("SIMULATOR_SHARED_RESOURCES_DIRECTORY", &home)] {
        sim.put(k, v.clone());
    }
    sim.put("PATH", ["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(|p| format!("{rt}{p}")).join(":"));
    sim.put("SIMULATOR_ARCHS", "arm64".into());
    // libarm64jit's log per process, inside the container; the device's translator settings (`x86sim translator`)
    sim.put("X86SIM_A64_LOG", "/private/var/tmp/x86sim-a64".into());
    sim.put("X86SIM_A64_DEVICE_CONF", dev.join("translator.conf").display().to_string());
    // two glibc malloc arenas for libarm64jit's process (one per thread kept tens of MB of freed JIT metadata)
    sim.put("GLIBC_TUNABLES", ["glibc.malloc.arena_max=2:glibc.malloc.trim_threshold=1048576"].into_iter().chain(env.val("A64_GLIBC_TUNABLES_EXTRA")).collect::<Vec<_>>().join(":"));
    sim.put("SIMFB_RING", ring.clone());
    // libarm64jit's debug stub and profiler requests: the host's run dir, where the tools look
    sim.put("X86SIM_A64_DEBUG_DIR", env.val("X86SIM_A64_DEBUG_DIR").map(String::from).unwrap_or_else(|| crate::rundir::run_dir().display().to_string()));
    // launchd jobs only see Bootstrap.Child: the JIT's flags and its scratch dir go through it
    for (k, v) in &env.0 {
        if (k.starts_with("X86SIM_A64_") && k != "X86SIM_A64_EXE" && k != "X86SIM_A64_LOG") || ["SIMFB_HZ", "X86SIM_SCRATCH", "X86SIM_OSLOG", "X86SIM_OSLOG_DIR"].contains(&k.as_str()) {
            sim.put(k, v.clone());
        }
    }
    let boot_time = std::fs::metadata(&data)?.modified()?.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (version, build) = system_version(&runtime, "ProductVersion").zip(system_version(&runtime, "ProductBuildVersion")).unwrap_or_else(|| ("27.0".into(), "24A434".into()));
    let name = std::fs::read_to_string(dev.join("name")).map(|n| n.trim().to_string()).ok().filter(|n| !n.is_empty()).unwrap_or_else(|| "x86sim".into());
    for (k, v) in [
        ("SIMULATOR_UDID", udid.clone()),
        ("SIMULATOR_DEVICE_NAME", name),
        ("SIMULATOR_RUNTIME_VERSION", version.clone()),
        ("SIMULATOR_RUNTIME_BUILD_VERSION", build.clone()),
        ("SIMULATOR_MODEL_IDENTIFIER", dt.model.clone()),
        ("SIMULATOR_PRODUCT_CLASS", dt.class.clone()),
        ("SIMULATOR_MAINSCREEN_WIDTH", dt.w.clone()),
        ("SIMULATOR_MAINSCREEN_HEIGHT", dt.h.clone()),
        ("SIMULATOR_MAINSCREEN_SCALE", dt.scale.clone()),
        ("SIMULATOR_MAINSCREEN_PITCH", dt.pitch.clone()),
        ("SIMULATOR_LEGACY_ASSET_SUFFIX", dt.suffix.clone()),
        ("SIMULATOR_CAPABILITIES", dv(&caps_path)),
        ("SIMULATOR_HOST_HOME", home.clone()),
        ("SIMULATOR_LOG_ROOT", format!("{home}/Library/Logs")),
        // libdispatch's memory-pressure source watches this file (without it: registered on fd -1, a crash)
        ("SIMULATOR_MEMORY_WARNINGS", format!("{home}/var/run/memory_warning_simulation")),
        ("SIMULATOR_BOOT_TIME", boot_time.to_string()),
        ("SIMULATOR_VERSION_INFO", format!("x86Sim - Device: x86sim ({udid}) - Runtime: {} {version} ({build})", platform.version_name())),
        // no XPC_SERVICE_NAME: launchd_sim gives each job its own label only when its environment has none
        ("XPC_SIMULATOR_LAUNCHD_NAME", format!("com.apple.CoreSimulator.SimDevice.{udid}")),
        ("LS_ENABLE_BUNDLE_LOCALIZATION_CACHING", "1".into()),
    ] {
        sim.put(k, v);
    }
    if iosurfaced.is_none() {
        sim.put("IOSURFACE_REMOTE_EMULATED", "1".into());
    }
    // metalhostd runs in the simulator: simshim skips sim2host framing for com.apple.metal.simulator*
    if !metal.is_empty() {
        sim.put("X86SIM_METAL_IN_SIM", "1".into());
    }
    for k in ["X86SIM_SIMSHIM_XPC_LOG", "X86SIM_SHIMLOG"] {
        if env.val(k).is_some() {
            sim.put(k, "1".into());
        }
    }
    // X86SIM_AUDIO_SOCKET=none: the devices stay, silent (AVPlayer refused every item with audio without an output device)
    if audio_socket != "none" {
        sim.put("X86SIM_AUDIO_SOCKET", dv(&audio_socket));
    }
    if env.val("X86SIM_AUDIO_LOG").is_some() {
        sim.put("X86SIM_AUDIO_LOG", "1".into());
    }
    if let Some(fb) = host("host/simfb/SimFramebuffer.framework/SimFramebuffer") {
        sim.put("SIMULATOR_FRAMEBUFFER_FRAMEWORK", fb);
    }
    // backboardd's SimulatorHID (applesim::hid, decided at every boot; the boot passes its choice, path and all, as
    // HID_USE; else decided here from X86SIM_HID): Apple's from the user's Xcode.xip when it is set up, with
    // host/indigohid as its host side (the boot's job), and a device with two integrated displays (iPhone Duo) gets
    // host/indigohid's hinge bundle, which runs Apple's and adds the hinge; else x86Sim's own (host/simhid), which does
    // all of it itself. X86SIM_HID=0 leaves input out.
    let hid = env.get(crate::applesim::HID_USE).and_then(crate::applesim::Hid::parse)
        .unwrap_or_else(|| crate::applesim::hid(platform.key(), env.get("X86SIM_HID").unwrap_or_default()));
    // the record of both choices, for later commands (applesim::recorded: health, ...): in the sim.env file only (below),
    // not in the device's processes' environment
    let records = format!("{}={}\n{}={}\n", crate::applesim::HID_USE, hid.record(), crate::applesim::BRIDGE_USE, bridge.record());
    match hid {
        crate::applesim::Hid::Apple(hid) => match host("host/indigohid/X86SimHinge.framework").filter(|_| disp > 1) {
            Some(hinge) => {
                sim.put("SIMULATOR_HID_SYSTEM_MANAGER", hinge);
                sim.put("X86SIM_APPLE_SIMHID", dv(&hid));
            }
            None => sim.put("SIMULATOR_HID_SYSTEM_MANAGER", dv(&hid)),
        },
        crate::applesim::Hid::Own(hid) => sim.put("SIMULATOR_HID_SYSTEM_MANAGER", dv(&hid)),
        crate::applesim::Hid::None(_) => {}
    }

    // HOME, CFFIXED_USER_HOME and TMPDIR only as defaults, as CoreSimulator: an app's own (its container) wins
    let child_env = sim.clone().unset("HOME").unset("CFFIXED_USER_HOME").unset("TMPDIR");
    let mut bootstrap = dict([
        ("AbortOnUnknownIPC", true.into()),
        ("CrashOnSIGTERMTimeout", false.into()),
        ("ExtensionWatchdog", 0.into()),
        ("LogServiceLifecycle", true.into()),
        ("LogToFlatFile", true.into()),
        ("RequireDomainBinding", true.into()),
        ("SIGTERMTimeout", 3.into()),
        ("UseGuardMalloc", false.into()),
        (
            "Bootstrap",
            dict([
                ("BinaryOrderPreference", "arm64".into()),
                ("CheckedAllocationsPosixSpawnFlagsGlobal", false.into()),
                ("Child", child_env.dict().into()),
                ("ChildDefaults", child.dict().into()),
                ("Self", sim.dict().into()),
                ("Paths", Value::Array(vec![dv(&daemons).into(), dv(&angels).into()])),
                // the canonical runtime path, as a Mac's mounted runtime: dyld_sim strips only its realpath
                ("SimulatorRuntimeRoot", rt.clone().into()),
            ])
            .into(),
        ),
    ]);
    // X86SIM_LAUNCHD_LOGIPC=1: launchd_sim logs its IPC and every bootstrap error
    if env.is("X86SIM_LAUNCHD_LOGIPC", "1") {
        bootstrap.extend(dict([("LogIPC", true.into()), ("LogAllBootstrapErrors", true.into())]));
    }
    write_xml(&data.join("var/run/launchd_bootstrap.plist"), bootstrap)?;
    std::fs::write(dev.join("sim.env"), sim.0.iter().map(|(k, v)| format!("{k}={v}\n")).collect::<String>() + &records)?;
    // the last boot's leftovers: its orientation (the device boots upright), Web Inspector and simax sockets
    let _ = std::fs::remove_file(data.join("orientation"));
    let rwi = rwi_socket(&ring, &udid);
    let _ = std::fs::remove_file(&rwi);
    let ax = format!("x86sim-ax-{udid}-");
    for e in rwi.parent().and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with(&ax) {
            let _ = std::fs::remove_file(e.path());
        }
    }
    Ok(udid)
}

/// Fits the capabilities' main display to the device type's screen (a type sharing a model's capabilities but not its
/// screen, as "Apple TV 4K (at 1080p)"); returns the number of integrated displays
fn fit_display(caps: &mut serde_json::Value, dt: &DevType) -> usize {
    use serde_json::Value as J;
    let num = |s: &str| s.parse::<f64>().unwrap_or(0.0);
    // a whole number as an integer, as the model files write them
    let n = |v: f64| if v.fract() == 0.0 { J::from(v as i64) } else { J::from(v) };
    let (w, h, scale) = (num(&dt.w), num(&dt.h), num(&dt.scale));
    let Some(c) = caps.get_mut("capabilities") else { return 0 };
    let integrated = c.get("displays").and_then(J::as_array).map(|d| d.iter().filter(|x| x["displayType"] == "integrated").count()).unwrap_or(0);
    let Some(d0) = c.get_mut("displays").and_then(|d| d.get_mut(0)) else { return integrated };
    let width = &d0["width"];
    if width.as_f64() == Some(w) && !width.to_string().contains('.') {
        return integrated;
    }
    // the same panel at fewer pixels: tvOS's dpi goes down with them, as in Apple's "at 1080p" profiles
    let ratio = w / width.as_f64().filter(|x| *x != 0.0).unwrap_or(w);
    if dt.platform == "tvos" {
        for k in ["hdpi", "vdpi"] {
            if let Some(v) = d0.get(k).and_then(J::as_f64) {
                d0[k] = n(v * ratio);
            }
        }
    }
    d0["width"] = J::from(w as i64);
    d0["height"] = J::from(h as i64);
    // Vision Pro "at 1080p" also halves the scale
    let new_scale = d0.get("scale").and_then(J::as_f64).filter(|s| *s != scale).map(|_| n(scale));
    if let Some(s) = &new_scale {
        d0["scale"] = s.clone();
    }
    if let Some(sd) = c.get_mut("ScreenDimensionsCapability").and_then(J::as_object_mut) {
        sd.insert("main-screen-width".into(), dt.w.clone().into());
        sd.insert("main-screen-height".into(), dt.h.clone().into());
        if let Some(s) = new_scale {
            sd.insert("main-screen-scale".into(), s);
            sd.insert("main-screen-pitch".into(), J::from(num(&dt.pitch)));
        }
    }
    integrated
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udid_is_uuid5_of_the_path() {
        // uuid.uuid5(uuid.NAMESPACE_URL, "/srv/projects/x86sim/var/device-a64")
        assert_eq!(udid(Path::new("/srv/projects/x86sim/var/device-a64")), "20E9856F-3080-5154-B2D2-C1472F9CBC99");
    }

    #[test]
    fn job_specs() {
        let Job::Ours { label, program, args, mach, env, load } = Job::parse("com.x86sim.a=host/a/a|-v|mach:x.y|env:K=1|env:K=2|load") else { panic!() };
        assert_eq!((label, program, args, mach, env, load), ("com.x86sim.a", "host/a/a", vec!["-v"], vec!["x.y"], BTreeMap::from([("K", "2")]), true));
        assert!(matches!(Job::parse("com.apple.lsd"), Job::Runtime("com.apple.lsd")));
    }

    #[test]
    fn feature_flag_values() {
        let dir = std::env::temp_dir().join(format!("mksim-ff-{}", std::process::id()));
        let dom = dir.join("System/Library/FeatureFlags/Domain");
        std::fs::create_dir_all(&dom).unwrap();
        write_xml(&dom.join("UIKit.plist"), dict([("on", dict([("DevelopmentPhase", "FeatureComplete".into())]).into()), ("off", dict([("Enabled", false.into())]).into())])).unwrap();
        let mut f = Flags { runtime: &dir, data: &dir.join("data"), domains: HashMap::new() };
        let cond = |k: &str, flag: &str, then: Value, els: Option<Value>| {
            let mut d = dict([(k, flag.into()), ("#Then", then)]);
            if let Some(e) = els {
                d.insert("#Else".into(), e);
            }
            Value::from(d)
        };
        let v = dict([
            ("a", cond("#IfFeatureFlagEnabled", "UIKit/on", "yes".into(), Some("no".into()))),
            ("b", cond("#IfFeatureFlagEnabled", "UIKit/off", "yes".into(), None)),
            ("c", cond("#IfFeatureFlagDisabled", "UIKit/off", 1.into(), None)),
            ("d", cond("#IfVariant", "HasInternalContent", 1.into(), Some(2.into()))),
            ("e", dict([("#IfVariant", "x".into()), ("#Then", dict([("t", 1.into())]).into()), ("keep", 3.into())]).into()),
        ]);
        let want = dict([("a", "yes".into()), ("c", 1.into()), ("d", 2.into()), ("e", dict([("keep", 3.into())]).into())]);
        assert_eq!(f.resolve(v.into()), Value::from(want));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn locales() {
        let e = |v: &str| Env::default().set("LANG", v);
        assert_eq!(locale(&e("de_DE.UTF-8")), "de_DE");
        assert_eq!(locale(&e("C.UTF-8")), "en_US");
        assert_eq!(locale(&e("sr_RS@latin")), "sr_RS");
        assert_eq!(locale(&Env::default().set("LANG", "fr_FR").set("LC_ALL", "")), "fr_FR");
    }

    #[test]
    fn missing_bridge_files_fall_back_to_our_own() {
        use crate::applesim::Bridge;
        let d = std::env::temp_dir().join(format!("mksim-bridge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("Library/LaunchDaemons")).unwrap();
        assert_eq!(usable_bridge(Bridge::Apple(d.clone())), Bridge::Own);
        assert_eq!(usable_bridge(Bridge::Standin(d.join("simbridge"))), Bridge::Own);
        std::fs::write(d.join("Library/LaunchDaemons/com.apple.CoreSimulator.bridge.plist"), "x").unwrap();
        std::fs::write(d.join("simbridge"), "x").unwrap();
        assert_eq!(usable_bridge(Bridge::Apple(d.clone())), Bridge::Apple(d.clone()));
        assert_eq!(usable_bridge(Bridge::Standin(d.join("simbridge"))), Bridge::Standin(d.join("simbridge")));
        assert_eq!(usable_bridge(Bridge::Own), Bridge::Own);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn standin_bridge_job() {
        let env = Env::default();
        let c = Ctx { env: &env, root: "/r".into(), dev: "/d".into(), data: "/d/data".into(), runtime: "/rt".into(), platform: Platform::Ios, climb: "/../..".into() };
        let v = plist::to_value(&standin_bridge(&c, Path::new("/r/host/simbridge/arm64/simbridge"))).unwrap();
        let d = v.as_dictionary().unwrap();
        assert_eq!(d.get("Label").and_then(Value::as_string), Some("com.apple.CoreSimulator.bridge"));
        assert_eq!(d.get("KeepAlive").and_then(Value::as_boolean), Some(true));
        let prog = d.get("ProgramArguments").and_then(Value::as_array).unwrap();
        assert_eq!(prog.iter().filter_map(Value::as_string).collect::<Vec<_>>(), vec![format!("/../..{DV}/r/host/simbridge/arm64/simbridge")]);
        let mach = d.get("MachServices").and_then(Value::as_dictionary).unwrap();
        assert_eq!(mach.keys().collect::<Vec<_>>(), vec!["com.apple.CoreSimulator.host_support"]);
        assert_eq!(d.get("StandardErrorPath").and_then(Value::as_string), Some(format!("{DV}/d/data/var/log/com.apple.CoreSimulator.bridge.log").as_str()));
    }
}
