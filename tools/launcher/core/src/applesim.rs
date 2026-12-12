//! Apple's own simulator parts the phones run (SimulatorHID, CoreSimulatorBridge, ...): taken from the user's
//! Xcode.xip (`extract`, read as a stream by xip.rs) into `$XDG_DATA_HOME/x86sim/applesim` (X86SIM_APPLESIM
//! overrides), never committed or shipped. The boot checks them (`problem`) and picks the phone's SimulatorHID (`hid`)
//! and the device side of simctl's app commands (`bridge`): Apple's when they are there, else x86Sim's own
//! (host/simhid; host/openurl's own.m), so a phone has input and app commands without anything from Xcode.
use anyhow::{bail, Result};
use serde::Serialize;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Bumped when what is taken changes: an older tree counts as missing
const FORMAT: u64 = 1;
/// x86Sim's platform names and CoreSimulator's Platforms/<name>
const PLATFORMS: [(&str, &str); 4] = [("ios", "iphoneos"), ("tvos", "appletvos"), ("watchos", "watchos"), ("xros", "xros")];
const REQUIRED: [&str; 4] = [
    "Library/Frameworks/SimulatorHID.framework/SimulatorHID",
    "Library/Frameworks/SimulatorHID.framework/Info.plist",
    "usr/libexec/CoreSimulatorBridge",
    "Library/LaunchDaemons/com.apple.CoreSimulator.bridge.plist",
];
pub const FIX: &str = "x86sim account download-xcode (a free Apple ID), or from an Xcode you have: x86sim ctl xip applesim <Xcode.xip | Xcode.app | XcodeSystemResources.pkg>";
/// What the parts add over x86Sim's own (a phone has input and app commands either way)
pub const ADDS: &str = "Apple's own SimulatorHID (input as in Apple's simulator) and CoreSimulatorBridge (simctl install, launch, ... as in Apple's simulator)";
/// sim.env's record of what a boot chose (`Hid::record`, `Bridge::record`): what the running phone has, for later
/// commands (health), whatever x86sim.env or the parts say now
pub const HID_USE: &str = "X86SIM_HID_USE";
pub const BRIDGE_USE: &str = "X86SIM_BRIDGE_USE";

pub fn dir() -> PathBuf {
    if let Some(d) = std::env::var_os("X86SIM_APPLESIM") {
        return PathBuf::from(d);
    }
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(".local/share"));
    data.join("x86sim/applesim")
}

/// A platform's dir of them ("ios": .../Platforms/iphoneos)
pub fn platform_dir(platform: &str) -> PathBuf {
    dir().join("Platforms").join(platform_name(platform))
}

fn platform_name(platform: &str) -> &str {
    PLATFORMS.iter().find(|p| p.0 == platform).map_or(platform, |p| p.1)
}

/// x86Sim's own SimulatorHID.framework (host/simhid/<arm64 dir>, built here by build/mac-build-arm64-shims.sh simhid)
/// for the platform, when it is there
pub fn own_hid(platform: &str) -> Option<PathBuf> {
    let arch = if platform == "ios" { "arm64".to_string() } else { format!("arm64-{platform}") };
    let p = crate::aot::repo_root().join("host/simhid").join(arch).join("SimulatorHID.framework");
    p.join("SimulatorHID").is_file().then_some(p)
}

/// x86Sim's own stand-in for Apple's CoreSimulatorBridge (host/simbridge/<arm64 dir>/simbridge, built here by
/// build/mac-build-arm64-shims.sh simbridge) for the platform, when it is there: the same host_support MIG interface
/// (docs/protocols/BRIDGE.md), run as the com.apple.CoreSimulator.bridge job with X86SIM_BRIDGE=standin
pub fn own_bridge(platform: &str) -> Option<PathBuf> {
    let arch = if platform == "ios" { "arm64".to_string() } else { format!("arm64-{platform}") };
    let p = crate::aot::repo_root().join("host/simbridge").join(arch).join("simbridge");
    p.is_file().then_some(p)
}

/// The SimulatorHID a phone's backboardd runs (SIMULATOR_HID_SYSTEM_MANAGER), decided at every boot
#[derive(Debug, Clone, PartialEq)]
pub enum Hid {
    /// Apple's (this SimulatorHID.framework of the user's Xcode.xip), with host/indigohid as its host side
    Apple(PathBuf),
    /// x86Sim's own (this host/simhid framework): it listens on simhid.sock itself
    Own(PathBuf),
    /// no input on this phone: why
    None(String),
}

impl Hid {
    /// One line for the boot log and status
    pub fn describe(&self) -> String {
        match self {
            Hid::Apple(_) => format!("Apple's SimulatorHID (CoreSimulator {} from Xcode.xip) with host/indigohid", version().unwrap_or_else(|| "?".into())),
            Hid::Own(_) => "x86Sim's own SimulatorHID (host/simhid)".into(),
            Hid::None(why) => format!("none: {why}"),
        }
    }

    /// One line for sim.env (HID_USE) and the boot's hand-over to mksimdevice: "apple <path>", "own <path>", "none <why>"
    pub fn record(&self) -> String {
        match self {
            Hid::Apple(p) => format!("apple {}", p.display()),
            Hid::Own(p) => format!("own {}", p.display()),
            Hid::None(why) => format!("none {why}"),
        }
    }

    pub fn parse(s: &str) -> Option<Hid> {
        let (kind, rest) = s.trim().split_once(' ').unwrap_or((s.trim(), ""));
        match kind {
            "apple" if !rest.is_empty() => Some(Hid::Apple(rest.into())),
            "own" if !rest.is_empty() => Some(Hid::Own(rest.into())),
            "none" => Some(Hid::None(rest.into())),
            _ => None,
        }
    }
}

/// The phone's SimulatorHID for `platform` ("ios", ...) and X86SIM_HID (`setting`): auto (default, also empty or 1):
/// Apple's when its parts are set up, else x86Sim's own; apple / own: only that one; 0 (off, none): no input.
pub fn hid(platform: &str, setting: &str) -> Hid {
    hid_in(&dir(), own_hid(platform), platform, setting)
}

fn hid_in(d: &Path, own: Option<PathBuf>, platform: &str, setting: &str) -> Hid {
    let apple = || match problem_in(d, Some(platform)) {
        None => Ok(d.join("Platforms").join(platform_name(platform)).join("Library/Frameworks/SimulatorHID.framework")),
        Some(why) => Err(why),
    };
    let own = || own.clone().ok_or_else(|| format!("x86Sim's own SimulatorHID is not built for {platform} (build/mac-build-arm64-shims.sh simhid)"));
    match setting.trim().to_ascii_lowercase().as_str() {
        "0" | "off" | "none" | "no" => Hid::None(format!("X86SIM_HID={setting}")),
        "apple" => apple().map_or_else(|why| Hid::None(format!("X86SIM_HID=apple: {why}")), Hid::Apple),
        "own" | "x86sim" => own().map_or_else(Hid::None, Hid::Own),
        _ => match (apple(), own()) {
            (Ok(a), _) => Hid::Apple(a),
            (Err(_), Ok(o)) => Hid::Own(o),
            (Err(a), Err(o)) => Hid::None(format!("{o}; {a}")),
        },
    }
}

/// The device side of simctl's app commands (install, launch, terminate, listapps, openurl, push, ...), decided at
/// every boot as the SimulatorHID is
#[derive(Debug, Clone, PartialEq)]
pub enum Bridge {
    /// Apple's CoreSimulatorBridge (this platform dir of the user's Xcode.xip: usr/libexec/CoreSimulatorBridge and its
    /// launchd plist) as the device's job; host/openurl is its client (bridge.m)
    Apple(PathBuf),
    /// x86Sim's own in-device code (host/openurl's own.m: FrontBoard, InstallCoordination, LaunchServices, ...)
    Own,
    /// x86Sim's stand-in for the Bridge itself (this host/simbridge build) as the device's job, answering the same
    /// host_support; host/openurl is its client as for Apple's (X86SIM_BRIDGE=standin)
    Standin(PathBuf),
    /// neither (X86SIM_BRIDGE=apple without Apple's parts): the app commands fail, saying why
    None(String),
}

impl Bridge {
    /// One line for the boot log and status
    pub fn describe(&self) -> String {
        match self {
            Bridge::Apple(_) => format!("Apple's CoreSimulatorBridge (CoreSimulator {} from Xcode.xip)", version().unwrap_or_else(|| "?".into())),
            Bridge::Own => "x86Sim's own (host/openurl)".into(),
            Bridge::Standin(_) => "x86Sim's stand-in for CoreSimulatorBridge (host/simbridge)".into(),
            Bridge::None(why) => format!("none: {why}"),
        }
    }

    /// One line for sim.env (BRIDGE_USE) and the boot's hand-over to mksimdevice: "apple <platform dir>", "own", "none <why>"
    pub fn record(&self) -> String {
        match self {
            Bridge::Apple(p) => format!("apple {}", p.display()),
            Bridge::Own => "own".into(),
            Bridge::Standin(p) => format!("standin {}", p.display()),
            Bridge::None(why) => format!("none {why}"),
        }
    }

    pub fn parse(s: &str) -> Option<Bridge> {
        let (kind, rest) = s.trim().split_once(' ').unwrap_or((s.trim(), ""));
        match kind {
            "apple" if !rest.is_empty() => Some(Bridge::Apple(rest.into())),
            "own" => Some(Bridge::Own),
            "standin" if !rest.is_empty() => Some(Bridge::Standin(rest.into())),
            "none" => Some(Bridge::None(rest.into())),
            _ => None,
        }
    }

    /// What host/openurl's job is told (its X86SIM_BRIDGE): which code serves the app commands
    pub fn job_mode(&self) -> &'static str {
        match self {
            Bridge::Apple(_) => "apple",
            Bridge::Own => "own",
            // the Bridge path (bridge.m), as for Apple's
            Bridge::Standin(_) => "standin",
            Bridge::None(_) => "none",
        }
    }
}

/// The app commands' device side for `platform` and X86SIM_BRIDGE (`setting`): auto (default, also empty or 1): Apple's
/// CoreSimulatorBridge when its parts are set up, else x86Sim's own; apple: only Apple's; own, or 0 (Apple's left out,
/// as before there was a fallback): x86Sim's own; standin: x86Sim's stand-in for the Bridge (host/simbridge), whether
/// or not Apple's parts are set up.
pub fn bridge(platform: &str, setting: &str) -> Bridge {
    bridge_in(&dir(), own_bridge(platform), platform, setting)
}

fn bridge_in(d: &Path, standin: Option<PathBuf>, platform: &str, setting: &str) -> Bridge {
    let apple = || match missing_in(d, Some(platform), &REQUIRED[2..]) {
        None => Ok(d.join("Platforms").join(platform_name(platform))),
        Some(why) => Err(why),
    };
    match setting.trim().to_ascii_lowercase().as_str() {
        "own" | "x86sim" | "0" | "off" | "no" => Bridge::Own,
        "standin" => standin.map_or_else(
            || Bridge::None(format!("X86SIM_BRIDGE=standin: x86Sim's stand-in is not built for {platform} (build/mac-build-arm64-shims.sh simbridge)")),
            Bridge::Standin,
        ),
        "apple" => apple().map_or_else(|why| Bridge::None(format!("X86SIM_BRIDGE=apple: {why}")), Bridge::Apple),
        _ => apple().map_or(Bridge::Own, Bridge::Apple),
    }
}

/// What a boot recorded in the device's sim.env (`HID_USE` / `BRIDGE_USE`); None for a device a boot of an older
/// x86Sim made
pub fn recorded(dev: &Path, key: &str) -> Option<String> {
    let t = std::fs::read_to_string(dev.join("sim.env")).ok()?;
    t.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=').map(String::from))
}

/// None when the parts are there, else why not and the fix. `platform` ("ios", ...): what a phone of it needs for input
/// (SimulatorHID; `bridge` checks the Bridge's own); None: every part of every platform.
pub fn problem(platform: Option<&str>) -> Option<String> {
    problem_in(&dir(), platform)
}

fn problem_in(d: &Path, platform: Option<&str>) -> Option<String> {
    missing_in(d, platform, if platform.is_some() { &REQUIRED[..1] } else { &REQUIRED[..] })
}

fn missing_in(d: &Path, platform: Option<&str>, required: &[&str]) -> Option<String> {
    let stamp: Option<serde_json::Value> = std::fs::read(d.join("stamp.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let Some(stamp) = stamp else {
        return Some(format!("Apple's simulator parts (SimulatorHID, CoreSimulatorBridge) are not set up: {FIX}"));
    };
    if stamp.get("format").and_then(|v| v.as_u64()) != Some(FORMAT) {
        return Some(format!("Apple's simulator parts in {} are from an older x86Sim: {FIX}", d.display()));
    }
    for (p, name) in PLATFORMS.iter().filter(|p| platform.is_none_or(|x| x == p.0)) {
        for r in required {
            if !d.join("Platforms").join(name).join(r).exists() {
                return Some(format!("{} is missing for {p} in {}: {FIX}", r.rsplit('/').next().unwrap_or(r), d.display()));
            }
        }
    }
    None
}

/// CoreSimulator's version the parts came from, when they are there
pub fn version() -> Option<String> {
    let b = std::fs::read(dir().join("stamp.json")).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&b).ok()?;
    v.get("coresimulator").and_then(|s| s.as_str()).map(String::from)
}

/// Where the parts came from, for a status line: "Xcode 27.2" (an Xcode.xip or Xcode.app), else the file they were
/// taken from (a bare XcodeSystemResources.pkg has no Xcode version: issue #312)
pub fn origin() -> Option<String> {
    origin_of(&std::fs::read(dir().join("stamp.json")).ok()?)
}

fn origin_of(stamp: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(stamp).ok()?;
    v.get("xcode").and_then(|s| s.as_str()).map(|x| format!("Xcode {x}")).or_else(|| {
        let src = v.get("source")?.as_str()?;
        Path::new(src).file_name().map(|n| n.to_string_lossy().into_owned())
    })
}

/// Under the package's CoreSimulator.framework: its version.plist and Platforms/<platform>/...
const CS: &str = "Library/Developer/PrivateFrameworks/CoreSimulator.framework/Versions/A/Resources/";
const XCODE_VERSION: &str = "Contents/version.plist";

/// stamp.json: where the parts came from (CoreSimulator's and Xcode's versions, the source file)
#[derive(Serialize)]
struct Stamp {
    component: &'static str,
    format: u64,
    coresimulator: Option<String>,
    xcode: Option<String>,
    build: Option<String>,
    source: PathBuf,
    source_size: u64,
    source_mtime: i64,
    files: usize,
    patched: Vec<String>,
}

/// Takes the parts out of an Xcode.xip (or Xcode.app / XcodeSystemResources.pkg) into `out`, replacing what is there
/// at once; members: other files of the .xip (a path as in Xcode.app, where to write it) taken in the same read of
/// the archive. Returns the line saying what it took.
pub fn extract_into(src: &Path, out: &Path, members: &[(String, PathBuf)], say: &mut dyn FnMut(&str)) -> Result<String> {
    let parent = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".applesim.{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::DirBuilder::new().mode(0o700).create(&tmp)?;
    let r = take(src, &tmp, members, say).and_then(|stamp| {
        if let Some(why) = problem_in(&tmp, None) {
            bail!("{}: {why}", src.display());
        }
        let old = PathBuf::from(format!("{}.old", out.display()));
        if out.exists() {
            let _ = std::fs::remove_dir_all(&old);
            std::fs::rename(out, &old)?;
        }
        std::fs::rename(&tmp, out)?;
        let _ = std::fs::remove_dir_all(&old);
        Ok(format!("Apple's simulator parts: CoreSimulator {}, {} files in {}", stamp.coresimulator.unwrap_or_default(), stamp.files, out.display()))
    });
    let _ = std::fs::remove_dir_all(&tmp);
    r
}

/// Takes them into `dir()`
pub fn extract(src: &Path, members: &[(String, PathBuf)], say: &mut dyn FnMut(&str)) -> Result<()> {
    let line = extract_into(src, &dir(), members, say)?;
    say(&line);
    Ok(())
}

fn take(src: &Path, root: &Path, members: &[(String, PathBuf)], say: &mut dyn FnMut(&str)) -> Result<Stamp> {
    let is_app = src.is_dir();
    let pkg = if is_app { src.join(crate::xip::SYSTEM_RESOURCES) } else { src.to_path_buf() };
    say(&if is_app {
        format!("reading {}", src.display())
    } else {
        format!("reading {} (the archive is streamed until the parts asked for)", src.display())
    });
    let (mut files, mut version, mut xcode) = (0, None::<plist::Dictionary>, None::<plist::Dictionary>);
    let mut left: Vec<&str> = if is_app { vec![] } else { members.iter().map(|m| m.0.as_str()).chain([XCODE_VERSION]).collect() };
    left.sort();
    left.dedup();
    crate::xip::system_resources(
        &pkg,
        &mut |e, r| {
            let Some(rel) = e.name.strip_prefix(CS) else { return Ok(true) };
            if rel == "version.plist" {
                version = Some(plist::from_bytes(&crate::xip::read_all(r)?)?);
            } else if rel.starts_with("Platforms/") {
                let p = root.join(rel);
                match e.mode & 0o170000 {
                    0o040000 => std::fs::create_dir_all(&p)?,
                    0o120000 => {
                        std::fs::create_dir_all(p.parent().unwrap_or(root))?;
                        if std::fs::symlink_metadata(&p).is_err() {
                            std::os::unix::fs::symlink(std::ffi::OsString::from_vec(crate::xip::read_all(r)?), &p)?;
                        }
                    }
                    0o100000 => {
                        std::fs::create_dir_all(p.parent().unwrap_or(root))?;
                        std::io::copy(r, &mut std::fs::File::create(&p)?)?;
                        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(e.mode & 0o777))?;
                        files += 1;
                    }
                    _ => {}
                }
            }
            Ok(true)
        },
        &mut |e, r| {
            if let Some(i) = left.iter().position(|m| *m == e.name) {
                left.swap_remove(i);
                let data = crate::xip::read_all(r)?;
                if e.name == XCODE_VERSION {
                    xcode = Some(plist::from_bytes(&data)?);
                }
                if let Some((_, dest)) = members.iter().find(|m| m.0 == e.name) {
                    std::fs::create_dir_all(dest.parent().unwrap_or(Path::new(".")))?;
                    std::fs::write(dest, data)?;
                }
            }
            Ok(!left.is_empty())
        },
    )?;
    if is_app {
        let vp = src.join(XCODE_VERSION);
        if vp.is_file() {
            xcode = Some(plist::from_file(&vp)?);
        }
        let mut missing = vec![];
        for (member, dest) in members {
            let p = src.join(member);
            if p.is_file() {
                std::fs::create_dir_all(dest.parent().unwrap_or(Path::new(".")))?;
                std::fs::copy(&p, dest)?;
            } else {
                missing.push(member.as_str());
            }
        }
        anyhow::ensure!(missing.is_empty(), "{}: not in it: {}", src.display(), missing.join(", "));
    } else {
        left.retain(|m| *m != XCODE_VERSION);
        anyhow::ensure!(left.is_empty(), "{}: not in it: {}", src.display(), left.join(", "));
    }
    anyhow::ensure!(files > 0, "{}: no CoreSimulator platform files in it", src.display());
    let get = |d: &Option<plist::Dictionary>, k: &str| d.as_ref().and_then(|d| d.get(k)).and_then(|v| v.as_string()).map(String::from);
    let meta = std::fs::metadata(src)?;
    let stamp = Stamp {
        component: "simulator-parts",
        format: FORMAT,
        coresimulator: get(&version, "CFBundleVersion"),
        xcode: get(&xcode, "CFBundleShortVersionString"),
        build: get(&xcode, "ProductBuildVersion"),
        source: std::path::absolute(src)?,
        source_size: meta.len(),
        source_mtime: meta.mtime(),
        files,
        patched: vec![],
    };
    let mut b = vec![];
    stamp.serialize(&mut serde_json::Serializer::with_formatter(&mut b, serde_json::ser::PrettyFormatter::with_indent(b" ")))?;
    std::fs::write(root.join("stamp.json"), b)?;
    Ok(stamp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xip::tests::xip;

    #[test]
    fn picks_apples_hid_else_our_own() {
        let d = std::env::temp_dir().join(format!("x86sim-applesim-hid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let own = Some(PathBuf::from("/x/host/simhid/arm64/SimulatorHID.framework"));
        // no parts: our own, or nothing when it is not built either
        assert_eq!(hid_in(&d, own.clone(), "ios", ""), Hid::Own(own.clone().unwrap()));
        assert_eq!(hid_in(&d, own.clone(), "ios", "auto"), Hid::Own(own.clone().unwrap()));
        assert!(matches!(hid_in(&d, None, "ios", ""), Hid::None(w) if w.contains("not built") && w.contains("not set up")));
        assert!(matches!(hid_in(&d, own.clone(), "ios", "apple"), Hid::None(w) if w.starts_with("X86SIM_HID=apple: ")));
        // the parts for iOS: Apple's, unless told otherwise
        let fw = d.join("Platforms/iphoneos/Library/Frameworks/SimulatorHID.framework");
        std::fs::create_dir_all(&fw).unwrap();
        std::fs::write(fw.join("SimulatorHID"), "x").unwrap();
        std::fs::write(d.join("stamp.json"), format!("{{\"format\": {FORMAT}}}")).unwrap();
        assert_eq!(hid_in(&d, own.clone(), "ios", ""), Hid::Apple(fw.clone()));
        assert_eq!(hid_in(&d, None, "ios", "apple"), Hid::Apple(fw.clone()));
        assert_eq!(hid_in(&d, own.clone(), "ios", "own"), Hid::Own(own.clone().unwrap()));
        assert!(matches!(hid_in(&d, own.clone(), "ios", "0"), Hid::None(w) if w == "X86SIM_HID=0"));
        // another platform's parts missing: ours there
        assert_eq!(hid_in(&d, own.clone(), "tvos", ""), Hid::Own(own.clone().unwrap()));
        // parts of an older x86Sim count as missing
        std::fs::write(d.join("stamp.json"), "{\"format\": 0}").unwrap();
        assert_eq!(hid_in(&d, own.clone(), "ios", ""), Hid::Own(own.unwrap()));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn picks_apples_bridge_else_our_own() {
        let d = std::env::temp_dir().join(format!("x86sim-applesim-bridge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        // no parts: x86Sim's own; apple: none, saying why
        assert_eq!(bridge_in(&d, None, "ios", ""), Bridge::Own);
        assert_eq!(bridge_in(&d, None, "ios", "auto"), Bridge::Own);
        assert!(matches!(bridge_in(&d, None, "ios", "apple"), Bridge::None(w) if w.starts_with("X86SIM_BRIDGE=apple: ") && w.contains("not set up")));
        // Apple's SimulatorHID alone is not the Bridge
        let pd = d.join("Platforms/iphoneos");
        std::fs::create_dir_all(pd.join("Library/Frameworks/SimulatorHID.framework")).unwrap();
        std::fs::write(pd.join("Library/Frameworks/SimulatorHID.framework/SimulatorHID"), "x").unwrap();
        std::fs::write(d.join("stamp.json"), format!("{{\"format\": {FORMAT}}}")).unwrap();
        assert_eq!(bridge_in(&d, None, "ios", ""), Bridge::Own);
        std::fs::create_dir_all(pd.join("usr/libexec")).unwrap();
        std::fs::write(pd.join("usr/libexec/CoreSimulatorBridge"), "x").unwrap();
        assert!(matches!(bridge_in(&d, None, "ios", "apple"), Bridge::None(w) if w.contains("com.apple.CoreSimulator.bridge.plist is missing for ios")));
        // the binary and its plist: Apple's, unless told otherwise (0 leaves Apple's out, as it did)
        std::fs::create_dir_all(pd.join("Library/LaunchDaemons")).unwrap();
        std::fs::write(pd.join("Library/LaunchDaemons/com.apple.CoreSimulator.bridge.plist"), "x").unwrap();
        assert_eq!(bridge_in(&d, None, "ios", ""), Bridge::Apple(pd.clone()));
        assert_eq!(bridge_in(&d, None, "ios", "apple"), Bridge::Apple(pd.clone()));
        assert_eq!(bridge_in(&d, None, "ios", "own"), Bridge::Own);
        assert_eq!(bridge_in(&d, None, "ios", "0"), Bridge::Own);
        assert_eq!(bridge_in(&d, None, "tvos", ""), Bridge::Own);
        // the stand-in only when asked for, with Apple's parts or without
        let st = Some(PathBuf::from("/r/host/simbridge/arm64/simbridge"));
        assert_eq!(bridge_in(&d, st.clone(), "ios", ""), Bridge::Apple(pd.clone()));
        assert_eq!(bridge_in(&d, st.clone(), "ios", "standin"), Bridge::Standin(st.clone().unwrap()));
        assert!(matches!(bridge_in(&d, None, "ios", "standin"), Bridge::None(w) if w.contains("stand-in is not built for ios")));
        // parts of an older x86Sim count as missing
        std::fs::write(d.join("stamp.json"), "{\"format\": 0}").unwrap();
        assert_eq!(bridge_in(&d, None, "ios", ""), Bridge::Own);
        assert_eq!(bridge_in(&d, st.clone(), "ios", "standin"), Bridge::Standin(st.unwrap()));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn records_round_trip() {
        for h in [Hid::Apple("/a/SimulatorHID.framework".into()), Hid::Own("/r/host/simhid/arm64/SimulatorHID.framework".into()), Hid::None("X86SIM_HID=apple: not set up".into()), Hid::None(String::new())] {
            assert_eq!(Hid::parse(&h.record()), Some(h));
        }
        for b in [Bridge::Apple("/a/Platforms/iphoneos".into()), Bridge::Own, Bridge::Standin("/r/host/simbridge/arm64/simbridge".into()), Bridge::None("X86SIM_BRIDGE=apple: missing".into())] {
            assert_eq!(Bridge::parse(&b.record()), Some(b));
        }
        // a setting is not a record (mksimdevice then decides itself)
        for s in ["", "auto", "apple", "own", "0"] {
            assert_eq!(Hid::parse(s).filter(|h| !matches!(h, Hid::None(_))), None, "{s}");
        }
        assert_eq!(Bridge::Own.job_mode(), "own");
        assert_eq!(Bridge::Standin("/s".into()).job_mode(), "standin");
        // sim.env's record
        let d = std::env::temp_dir().join(format!("x86sim-applesim-rec-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("sim.env"), format!("SIMULATOR_UDID=X\n{HID_USE}=own /r/f\n{BRIDGE_USE}=own\n")).unwrap();
        assert_eq!(recorded(&d, HID_USE).as_deref().and_then(Hid::parse), Some(Hid::Own("/r/f".into())));
        assert_eq!(recorded(&d, BRIDGE_USE).as_deref().and_then(Bridge::parse), Some(Bridge::Own));
        assert_eq!(recorded(&d, "X86SIM_HID"), None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn origin_names_xcode_or_the_file() {
        assert_eq!(origin_of(br#"{"xcode": "27.2", "source": "/d/Xcode_27.2.xip"}"#).as_deref(), Some("Xcode 27.2"));
        assert_eq!(origin_of(br#"{"xcode": null, "source": "/d/XcodeSystemResources.pkg"}"#).as_deref(), Some("XcodeSystemResources.pkg"));
        assert_eq!(origin_of(b"{}"), None);
    }

    #[test]
    fn extracts_platforms_stamp_and_members() {
        let d = std::env::temp_dir().join(format!("x86sim-applesim-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let ver = |k: &str, v: &str| {
            let mut b = vec![];
            plist::to_writer_xml(&mut b, &plist::Value::Dictionary([(k.to_string(), plist::Value::from(v))].into_iter().collect())).unwrap();
            b
        };
        let names: Vec<String> = PLATFORMS.iter().flat_map(|(_, p)| REQUIRED.iter().map(move |r| format!("./{CS}Platforms/{p}/{r}"))).collect();
        let (cs, xc) = (ver("CFBundleVersion", "1174.21"), ver("CFBundleShortVersionString", "27.2"));
        let csv = format!("./{CS}version.plist");
        let link = format!("./{CS}Platforms/xros/Library/Current");
        let mut pkg: Vec<(&str, u32, &[u8])> = names.iter().map(|n| (n.as_str(), 0o100755, &b"x"[..])).collect();
        pkg.extend([(csv.as_str(), 0o100644, &cs[..]), (link.as_str(), 0o120777, b"Frameworks"), ("./Library/Other", 0o100644, b"no")]);
        let app = [("./Xcode.app/Contents/version.plist", 0o100644, &xc[..]), ("./Xcode.app/Contents/Developer/usr/bin/tool", 0o100755, b"tool")];
        let src = d.join("Xcode.xip");
        std::fs::write(&src, xip(&app, &pkg)).unwrap();
        let out = d.join("applesim");
        let members = [("Contents/Developer/usr/bin/tool".to_string(), d.join("m/tool")), ("Contents/version.plist".to_string(), d.join("m/version.plist"))];
        let line = extract_into(&src, &out, &members, &mut |_| {}).unwrap();
        assert!(line.contains("CoreSimulator 1174.21, 16 files"), "{line}");
        assert_eq!(problem_in(&out, None), None);
        let hid = out.join("Platforms/iphoneos").join(REQUIRED[0]);
        assert_eq!(std::fs::metadata(&hid).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read_link(out.join("Platforms/xros/Library/Current")).unwrap(), Path::new("Frameworks"));
        assert!(!out.join("Library").exists());
        assert_eq!(std::fs::read(d.join("m/tool")).unwrap(), b"tool");
        assert_eq!(std::fs::read(d.join("m/version.plist")).unwrap(), xc);
        let stamp: serde_json::Value = serde_json::from_slice(&std::fs::read(out.join("stamp.json")).unwrap()).unwrap();
        assert_eq!((stamp["format"].as_u64(), stamp["xcode"].as_str(), stamp["files"].as_u64()), (Some(FORMAT), Some("27.2"), Some(16)));
        // a member not in the .xip fails and leaves the old tree
        assert!(extract_into(&src, &out, &[("Contents/none".into(), d.join("m/none"))], &mut |_| {}).is_err());
        assert_eq!(problem_in(&out, None), None);

        // unpacked Xcode.app directory fixture: extracts XcodeSystemResources.pkg and direct members
        let xcode_app = d.join("Xcode.app");
        let pkg_path = xcode_app.join(crate::xip::SYSTEM_RESOURCES);
        std::fs::create_dir_all(pkg_path.parent().unwrap()).unwrap();
        let pkg_bytes = crate::xip::tests::xar(&[("Bom", b"bom"), ("Payload", &crate::xip::tests::pbzx(&crate::xip::tests::cpio(&pkg), 64))]);
        std::fs::write(&pkg_path, pkg_bytes).unwrap();
        std::fs::write(xcode_app.join("Contents/version.plist"), &xc).unwrap();
        std::fs::create_dir_all(xcode_app.join("Contents/Developer/usr/bin")).unwrap();
        let tool = xcode_app.join("Contents/Developer/usr/bin/tool");
        std::fs::write(&tool, b"tool-app").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out_app = d.join("applesim-app");
        let members_app = [("Contents/Developer/usr/bin/tool".to_string(), d.join("m-app/tool")), ("Contents/version.plist".to_string(), d.join("m-app/version.plist"))];
        let line_app = extract_into(&xcode_app, &out_app, &members_app, &mut |_| {}).unwrap();
        assert!(line_app.contains("CoreSimulator 1174.21, 16 files"), "{line_app}");
        assert_eq!(problem_in(&out_app, None), None);
        assert_eq!(std::fs::read(d.join("m-app/tool")).unwrap(), b"tool-app");
        assert_eq!(std::fs::metadata(d.join("m-app/tool")).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read(d.join("m-app/version.plist")).unwrap(), xc);
        let stamp_app: serde_json::Value = serde_json::from_slice(&std::fs::read(out_app.join("stamp.json")).unwrap()).unwrap();
        assert_eq!((stamp_app["format"].as_u64(), stamp_app["xcode"].as_str(), stamp_app["files"].as_u64()), (Some(FORMAT), Some("27.2"), Some(16)));
        assert!(extract_into(&xcode_app, &out_app, &[("Contents/none".into(), d.join("m-app/none"))], &mut |_| {}).is_err());
        assert_eq!(problem_in(&out_app, None), None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The host_support routine table in its three places (the stand-in's wire host/simbridge/hswire.h, the client
    /// host/openurl/bridge.m, docs/protocols/BRIDGE.md) agrees, and the doc's request / reply sizes (Apple's MIG
    /// stubs') follow from each routine's arguments as hswire.h lays them out
    #[test]
    fn host_support_tables_agree() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let read = |p: &str| std::fs::read_to_string(root.join(p)).unwrap();
        let entry = regex_lite::Regex::new(r#"\{ "(\w+)", (\d+), "(\w*)", "(\w*)" \}"#).unwrap();
        let table = |src: &str| -> Vec<(u32, String, String, String)> {
            entry.captures_iter(src).map(|c| (c[2].parse().unwrap(), c[1].into(), c[3].into(), c[4].into())).collect()
        };
        let wire = table(&read("host/simbridge/hswire.h"));
        let client = table(&read("host/openurl/bridge.m"));
        let row = regex_lite::Regex::new(r"(?m)^\| (\d{4}) \| (\w+) \| (\w*) ?\| (\w*) ?\| (0x[0-9a-f]+) \| (\d+) \|$").unwrap();
        let doc: Vec<_> = row.captures_iter(&read("docs/protocols/BRIDGE.md")).map(|c| {
            (c[1].parse::<u32>().unwrap(), c[2].to_string(), c[3].to_string(), c[4].to_string(),
             usize::from_str_radix(&c[5][2..], 16).unwrap(), c[6].parse::<usize>().unwrap())
        }).collect();
        assert_eq!((wire.len(), client.len(), doc.len()), (51, 51, 51));
        for (k, w) in wire.iter().enumerate() {
            assert_eq!(w.0, 1000 + k as u32, "{}", w.1);
            let (c, d) = (&client[k], &doc[k]);
            assert_eq!((&c.0, &c.1, &c.2), (&w.0, &w.1, &w.2), "bridge.m: {}", w.1);
            // bridge.m reads 1038's and 1047's plain u32 answers as a u64 (docs/protocols/BRIDGE.md)
            assert_eq!(if c.3 == "q" && w.3 == "u" { "u" } else { c.3.as_str() }, w.3, "bridge.m out: {}", w.1);
            assert_eq!((d.0, &d.1, &d.2, &d.3), (w.0, &w.1, &w.2, &w.3), "BRIDGE.md: {}", w.1);
            let n = |s: &str, ch: char| s.chars().filter(|&x| x == ch).count();
            let obj = w.2.contains('o');
            let req = 0x18 + if obj { 4 + 16 } else { 0 } + if w.2.is_empty() { 0 } else { 8 }
                + w.2.chars().map(|ch| match ch { 's' => 0x800, 'i' | 'o' => 4, _ => 8 }).sum::<usize>();
            let objs = n(&w.3, 'o');
            let rep = if objs > 0 { 0x18 + 4 + objs * 16 + 8 + n(&w.3, 'i') * 4 + objs * 4 } else { 0x24 + n(&w.3, 'q') * 8 + n(&w.3, 'u') * 4 };
            assert_eq!((req, rep), (d.4, d.5), "sizes: {}", w.1);
        }
    }
}
