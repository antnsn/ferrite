//! Ferrite's place on the Mac: being the app that opens `.torrent` files and
//! magnet links, and replacing the app with a newer release.

use std::ffi::{CString, c_char, c_void};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr::null;

use ferrite_api::update;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2_app_kit::NSWorkspace;
use objc2_foundation::{NSBundle, NSDictionary, NSNumber, NSString, NSURL};
use serde_json::{Value, json};

use crate::native::{BUNDLE_ID, ns};

/// A Core Foundation object, as the C interfaces below take and return it.
type CFTypeRef = *const c_void;
type OSStatus = i32;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(object: CFTypeRef);
}

/// A Foundation object as the Core Foundation object it also is.
fn cf<T>(object: &T) -> CFTypeRef {
    (object as *const T).cast()
}

/// A string the caller was handed and now owns.
fn take_string(string: CFTypeRef) -> Option<String> {
    unsafe { Retained::from_raw(string as *mut NSString) }.map(|s| s.to_string())
}

/// The app bundle this process runs from. A bare binary has none.
fn bundle() -> Option<PathBuf> {
    let main = NSBundle::mainBundle();
    main.bundleIdentifier()?;
    let path = PathBuf::from(main.bundlePath().to_string());
    (path.extension()? == "app").then_some(path)
}

// ---- default app -----------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Torrent,
    Magnet,
}

const KINDS: [Kind; 2] = [Kind::Torrent, Kind::Magnet];
/// The type `Info.plist` gives `.torrent` files.
const TORRENT_TYPE: &str = "org.bittorrent.torrent";
const MAGNET_SCHEME: &str = "magnet";
/// `kLSRolesAll`: whatever an app does with the files it opens.
const ALL_ROLES: u32 = 0xFFFF_FFFF;

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn LSCopyDefaultRoleHandlerForContentType(content_type: CFTypeRef, roles: u32) -> CFTypeRef;
    fn LSSetDefaultRoleHandlerForContentType(content_type: CFTypeRef, roles: u32, bundle_id: CFTypeRef) -> OSStatus;
    fn LSCopyDefaultHandlerForURLScheme(scheme: CFTypeRef) -> CFTypeRef;
    fn LSSetDefaultHandlerForURLScheme(scheme: CFTypeRef, bundle_id: CFTypeRef) -> OSStatus;
}

/// What the system says about default apps, by bundle identifier. The rules
/// in [`settle`] go through this, so that they can be tested without
/// changing what the Mac opens torrents with.
trait Defaults {
    fn handler(&self, kind: Kind) -> Option<String>;
    fn set_handler(&mut self, kind: Kind, bundle_id: &str) -> bool;
    fn installed(&self, bundle_id: &str) -> bool;
}

struct LaunchServices;

impl Defaults for LaunchServices {
    fn handler(&self, kind: Kind) -> Option<String> {
        let (torrent, magnet) = (ns(TORRENT_TYPE), ns(MAGNET_SCHEME));
        take_string(unsafe {
            match kind {
                Kind::Torrent => LSCopyDefaultRoleHandlerForContentType(cf(&*torrent), ALL_ROLES),
                Kind::Magnet => LSCopyDefaultHandlerForURLScheme(cf(&*magnet)),
            }
        })
    }

    fn set_handler(&mut self, kind: Kind, bundle_id: &str) -> bool {
        let (torrent, magnet, id) = (ns(TORRENT_TYPE), ns(MAGNET_SCHEME), ns(bundle_id));
        let status = unsafe {
            match kind {
                Kind::Torrent => LSSetDefaultRoleHandlerForContentType(cf(&*torrent), ALL_ROLES, cf(&*id)),
                Kind::Magnet => LSSetDefaultHandlerForURLScheme(cf(&*magnet), cf(&*id)),
            }
        };
        status == 0
    }

    fn installed(&self, bundle_id: &str) -> bool {
        NSWorkspace::sharedWorkspace().URLForApplicationWithBundleIdentifier(&ns(bundle_id)).is_some()
    }
}

/// Written down when Ferrite makes itself the default app: who opened
/// torrent files and magnet links before, to hand them back to.
#[derive(Clone, Debug, Default, PartialEq)]
struct Claim {
    torrent: Option<String>,
    magnet: Option<String>,
}

impl Claim {
    fn previous(&mut self, kind: Kind) -> &mut Option<String> {
        match kind {
            Kind::Torrent => &mut self.torrent,
            Kind::Magnet => &mut self.magnet,
        }
    }

    fn read(file: &Path) -> Option<Claim> {
        let v: Value = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
        let id = |key: &str| v[key].as_str().map(str::to_string);
        Some(Claim { torrent: id("torrent"), magnet: id("magnet") })
    }

    fn write(&self, file: &Path) {
        let _ = fs::write(file, json!({ "torrent": self.torrent, "magnet": self.magnet }).to_string());
    }
}

/// Bring the system in line with the setting, given the claim an earlier
/// call left. Returns the claim to keep.
///
/// macOS has no way to stop being a candidate: an app that says in its
/// `Info.plist` that it opens torrents is one. So switching the setting on
/// takes the two defaults and notes who had them, and switching it off gives
/// them back to those apps. In between nothing is touched: a default the
/// user has since changed in the Finder stays as they chose.
fn settle(system: &mut impl Defaults, want: bool, claim: Option<Claim>) -> Option<Claim> {
    let ours = |id: &Option<String>| id.as_deref().is_some_and(|id| id.eq_ignore_ascii_case(BUNDLE_ID));
    match (want, claim) {
        (true, None) => {
            let mut claim = Claim::default();
            let mut any = false;
            for kind in KINDS {
                let before = system.handler(kind);
                if ours(&before) {
                    any = true;
                } else if system.set_handler(kind, BUNDLE_ID) {
                    any = true;
                    *claim.previous(kind) = before;
                }
            }
            any.then_some(claim)
        }
        (true, claim) => claim,
        (false, Some(mut claim)) => {
            for kind in KINDS {
                // Only what is still Ferrite's is handed back, and only to
                // an app that is still there to take it.
                if let Some(previous) = claim.previous(kind).take().filter(|_| ours(&system.handler(kind))) {
                    if system.installed(&previous) {
                        system.set_handler(kind, &previous);
                    }
                }
            }
            None
        }
        (false, None) => None,
    }
}

/// Make Ferrite the app that opens `.torrent` files and magnet links, or
/// stop being it; see [`settle`]. Runs whenever the configuration is
/// applied. False if it was to become the default app and the system did
/// not let it.
pub fn set_default_app(state_dir: &Path, want: bool) -> bool {
    // Only an app bundle is something the system opens files with.
    if bundle().is_none() {
        return true;
    }
    let file = state_dir.join("default-app.json");
    let before = Claim::read(&file);
    let after = settle(&mut LaunchServices, want, before.clone());
    if after != before {
        match &after {
            Some(claim) => claim.write(&file),
            None => drop(fs::remove_file(&file)),
        }
    }
    !want || after.is_some()
}

// ---- updates ---------------------------------------------------------------

/// The release file the app updates itself from, and what the app is called
/// inside it.
const ASSET: &str = "Ferrite-macos.zip";
const APP_IN_ASSET: &str = "Ferrite.app";

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecCodeInfoFlags: CFTypeRef;
    fn SecStaticCodeCreateWithPath(path: CFTypeRef, flags: u32, code: *mut CFTypeRef) -> OSStatus;
    fn SecCodeCopySigningInformation(code: CFTypeRef, flags: u32, information: *mut CFTypeRef) -> OSStatus;
    fn SecCodeCopyDesignatedRequirement(code: CFTypeRef, flags: u32, requirement: *mut CFTypeRef) -> OSStatus;
    fn SecRequirementCopyString(requirement: CFTypeRef, flags: u32, text: *mut CFTypeRef) -> OSStatus;
    fn SecRequirementCreateWithString(text: CFTypeRef, flags: u32, requirement: *mut CFTypeRef) -> OSStatus;
    fn SecStaticCodeCheckValidity(code: CFTypeRef, flags: u32, requirement: CFTypeRef) -> OSStatus;
}

unsafe extern "C" {
    fn access(path: *const c_char, mode: i32) -> i32;
    fn renamex_np(from: *const c_char, to: *const c_char, flags: u32) -> i32;
}

const W_OK: i32 = 2;
const RENAME_SWAP: u32 = 2;
/// `kSecCodeSignatureAdhoc`: signed, but by nobody.
const ADHOC: u32 = 0x2;
/// What `codesign --verify --deep --strict` checks: every architecture
/// (`kSecCSCheckAllArchitectures`), the programs inside the app
/// (`kSecCSCheckNestedCode`), and no leniency (`kSecCSStrictValidate`).
const CHECK: u32 = 1 | (1 << 3) | (1 << 4);

/// A Core Foundation object this code owns.
struct Owned(CFTypeRef);

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) }
    }
}

fn c_path(path: &Path) -> Result<CString, String> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| format!("{} is not a usable path", path.display()))
}

fn writable(path: &Path) -> bool {
    c_path(path).is_ok_and(|p| unsafe { access(p.as_ptr(), W_OK) } == 0)
}

fn static_code(app: &Path) -> Option<Owned> {
    let url = NSURL::fileURLWithPath_isDirectory(&ns(&app.to_string_lossy()), true);
    let mut code = null();
    (unsafe { SecStaticCodeCreateWithPath(cf(&*url), 0, &mut code) } == 0 && !code.is_null()).then(|| Owned(code))
}

/// What says "this app, from the one who signed it" about the app at `app`:
/// its designated requirement, as text. `None` for an app that is not
/// signed, or is signed ad hoc as `bundle.sh` does by itself: there is then
/// no signer for a newer copy to share.
fn signer_of(app: &Path) -> Option<String> {
    let code = static_code(app)?;
    unsafe {
        let mut information = null();
        if SecCodeCopySigningInformation(code.0, 0, &mut information) != 0 {
            return None;
        }
        let information: Retained<NSDictionary<NSString, AnyObject>> = Retained::from_raw(information as *mut _)?;
        let flags = information.objectForKey(&*(kSecCodeInfoFlags as *const NSString))?.downcast::<NSNumber>().ok()?;
        if flags.unsignedIntValue() & ADHOC != 0 {
            return None;
        }
        let mut requirement = null();
        if SecCodeCopyDesignatedRequirement(code.0, 0, &mut requirement) != 0 || requirement.is_null() {
            return None;
        }
        let requirement = Owned(requirement);
        let mut text = null();
        if SecRequirementCopyString(requirement.0, 0, &mut text) != 0 {
            return None;
        }
        take_string(text)
    }
}

/// Whether the app at `app` is whole, as it was signed, and meets
/// `requirement`.
fn signed_as(app: &Path, requirement: &str) -> Result<(), String> {
    let refused = |status: OSStatus| format!("the download is not signed the way this copy of Ferrite is (code signing error {status})");
    let code = static_code(app).ok_or("the download holds no app")?;
    let text = ns(requirement);
    let mut wanted = null();
    let status = unsafe { SecRequirementCreateWithString(cf(&*text), 0, &mut wanted) };
    if status != 0 || wanted.is_null() {
        return Err(refused(status));
    }
    let wanted = Owned(wanted);
    match unsafe { SecStaticCodeCheckValidity(code.0, CHECK, wanted.0) } {
        0 => Ok(()),
        status => Err(refused(status)),
    }
}

/// The app this process runs from and what an update of it must be signed
/// as, if this copy can be replaced by a newer one.
fn replaceable() -> Option<(PathBuf, String)> {
    let app = bundle()?;
    // Opened straight from the folder it was downloaded to, the app runs
    // from a read-only copy that macOS keeps elsewhere (App Translocation).
    if app.components().any(|c| c.as_os_str() == "AppTranslocation") {
        return None;
    }
    // In a folder this user may change, and theirs to change itself.
    let programs = app.join("Contents").join("MacOS");
    if ![app.parent()?, app.as_path(), programs.as_path()].into_iter().all(writable) {
        return None;
    }
    let requirement = signer_of(&app)?;
    Some((app, requirement))
}

/// A hidden name next to the app: on its volume, so that moving between
/// the two is a rename.
fn beside(app: &Path, what: &str) -> PathBuf {
    let name = app.file_name().unwrap_or_default().to_string_lossy();
    app.with_file_name(format!(".{name}.{what}"))
}

fn run(program: &str, args: &[&Path]) -> Result<(), String> {
    let output = Command::new(program).args(args).output().map_err(|e| format!("could not run {program}: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    Err(format!("{program} failed: {}", said.lines().next().unwrap_or("no reason given")))
}

/// Put the app at `new` where `app` is. Afterwards the one that was there
/// is at `new`.
fn swap(new: &Path, app: &Path) -> Result<(), String> {
    let (from, to) = (c_path(new)?, c_path(app)?);
    if unsafe { renamex_np(from.as_ptr(), to.as_ptr(), RENAME_SWAP) } == 0 {
        return Ok(());
    }
    swap_in_steps(new, app)
}

/// [`swap`] on a volume that cannot exchange two names in one step: the
/// old one out, the new one in, and the old one back if that does not work.
fn swap_in_steps(new: &Path, app: &Path) -> Result<(), String> {
    let old = beside(app, "old");
    let _ = fs::remove_dir_all(&old);
    fs::rename(app, &old).map_err(|e| format!("could not move the running version aside: {e}"))?;
    if let Err(e) = fs::rename(new, app) {
        let _ = fs::rename(&old, app);
        return Err(format!("could not put the new version in place: {e}"));
    }
    let _ = fs::rename(&old, new);
    Ok(())
}

/// Install the verified release file `zip` over the app at `app`.
///
/// The file is unpacked in the update folder and must be signed as
/// `requirement` says before it gets anywhere near the app. It then takes
/// the app's place in one step. This process keeps running the programs it
/// has loaded; whatever starts the app from now on starts the new one.
fn install(zip: &Path, app: &Path, requirement: &str) -> Result<(), String> {
    let unpacked = zip.with_file_name("unpacked");
    let _ = fs::remove_dir_all(&unpacked);
    let staged = beside(app, "update");
    let _ = fs::remove_dir_all(&staged);
    let result = autoreleasepool(|_| {
        run("/usr/bin/ditto", &[Path::new("-x"), Path::new("-k"), zip, unpacked.as_path()])?;
        let fresh = unpacked.join(APP_IN_ASSET);
        signed_as(&fresh, requirement)?;
        if fs::rename(&fresh, &staged).is_err() {
            // The app is on another volume than the update folder: what
            // arrives there is a copy, so it is checked again.
            run("/usr/bin/ditto", &[fresh.as_path(), staged.as_path()])?;
            signed_as(&staged, requirement)?;
        }
        swap(&staged, app)
    });
    // After a swap this is the version that was running; before one, a
    // copy that did not make it.
    let _ = fs::remove_dir_all(&staged);
    let _ = fs::remove_dir_all(&unpacked);
    result
}

/// What the updater needs to know about this copy. It can install a
/// release only if it is an app bundle signed by someone, in a place this
/// user may change; any other copy is only told that a new version is out.
pub fn update_target(state_dir: &Path) -> update::Target {
    let dir = state_dir.join("update");
    let apply = replaceable().map(|(app, requirement)| {
        // What an update that was cut short may have left.
        for leftover in [beside(&app, "update"), beside(&app, "old"), dir.join("unpacked")] {
            let _ = fs::remove_dir_all(leftover);
        }
        Box::new(move |zip: &Path| install(zip, &app, &requirement)) as update::Apply
    });
    update::Target { asset: ASSET, dir, apply }
}

/// Start the app again once this process has ended. The system would start
/// it without what Ferrite was told through its environment (another
/// profile, say), so that is passed on.
pub fn relaunch() {
    let Some(app) = bundle() else { return };
    let wait = r#"while kill -0 "$0" 2>/dev/null; do /bin/sleep 0.2; done; exec /usr/bin/open "$@""#;
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(wait).arg(std::process::id().to_string());
    for (name, value) in std::env::vars().filter(|(name, _)| name.starts_with("FERRITE_")) {
        command.arg("--env").arg(format!("{name}={value}"));
    }
    // Its own process group: it is to outlive this process.
    command.arg(app).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    let _ = command.spawn();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    const OTHER: &str = "org.example.other";

    /// A Mac with some apps on it.
    struct Mac {
        torrent: Option<String>,
        magnet: Option<String>,
        apps: HashSet<&'static str>,
        refuses: bool,
        sets: usize,
    }

    impl Mac {
        fn with(handler: Option<&str>) -> Mac {
            let handler = handler.map(str::to_string);
            Mac { torrent: handler.clone(), magnet: handler, apps: HashSet::from([OTHER, BUNDLE_ID]), refuses: false, sets: 0 }
        }

        fn slot(&mut self, kind: Kind) -> &mut Option<String> {
            match kind {
                Kind::Torrent => &mut self.torrent,
                Kind::Magnet => &mut self.magnet,
            }
        }

        fn handlers(&self) -> (Option<&str>, Option<&str>) {
            (self.torrent.as_deref(), self.magnet.as_deref())
        }
    }

    impl Defaults for Mac {
        fn handler(&self, kind: Kind) -> Option<String> {
            match kind {
                Kind::Torrent => self.torrent.clone(),
                Kind::Magnet => self.magnet.clone(),
            }
        }

        fn set_handler(&mut self, kind: Kind, bundle_id: &str) -> bool {
            self.sets += 1;
            if self.refuses {
                return false;
            }
            *self.slot(kind) = Some(bundle_id.to_string());
            true
        }

        fn installed(&self, bundle_id: &str) -> bool {
            self.apps.contains(bundle_id)
        }
    }

    #[test]
    fn the_setting_takes_the_defaults_and_gives_them_back() {
        let mut mac = Mac::with(Some(OTHER));
        // Off and never on: the system is not even asked.
        assert_eq!(settle(&mut mac, false, None), None);
        assert_eq!((mac.handlers(), mac.sets), ((Some(OTHER), Some(OTHER)), 0));

        let claim = settle(&mut mac, true, None).expect("taken");
        assert_eq!(mac.handlers(), (Some(BUNDLE_ID), Some(BUNDLE_ID)));
        assert_eq!(claim, Claim { torrent: Some(OTHER.into()), magnet: Some(OTHER.into()) });

        // Applied again, as at every start: nothing more happens.
        assert_eq!(settle(&mut mac, true, Some(claim.clone())), Some(claim.clone()));
        assert_eq!(mac.sets, 2);

        assert_eq!(settle(&mut mac, false, Some(claim)), None);
        assert_eq!(mac.handlers(), (Some(OTHER), Some(OTHER)));
    }

    #[test]
    fn a_choice_the_user_made_since_is_left_alone() {
        let mut mac = Mac::with(Some(OTHER));
        let claim = settle(&mut mac, true, None).unwrap();
        // In the Finder: magnet links go to a third app.
        mac.magnet = Some("org.example.third".into());

        // Still on: Ferrite does not take the links back.
        assert_eq!(settle(&mut mac, true, Some(claim.clone())), Some(claim.clone()));
        assert_eq!(mac.handlers(), (Some(BUNDLE_ID), Some("org.example.third")));

        // Off: only the files, which are still Ferrite's, go back.
        assert_eq!(settle(&mut mac, false, Some(claim)), None);
        assert_eq!(mac.handlers(), (Some(OTHER), Some("org.example.third")));
    }

    #[test]
    fn nothing_is_handed_to_an_app_that_is_gone_or_was_never_there() {
        // Nobody opened torrents before.
        let mut mac = Mac::with(None);
        let claim = settle(&mut mac, true, None).unwrap();
        assert_eq!(claim, Claim::default());
        assert_eq!(settle(&mut mac, false, Some(claim)), None);
        assert_eq!(mac.handlers(), (Some(BUNDLE_ID), Some(BUNDLE_ID)));

        // The app that did has been removed since.
        let mut mac = Mac::with(Some(OTHER));
        let claim = settle(&mut mac, true, None).unwrap();
        mac.apps.remove(OTHER);
        assert_eq!(settle(&mut mac, false, Some(claim)), None);
        assert_eq!(mac.handlers(), (Some(BUNDLE_ID), Some(BUNDLE_ID)));
    }

    #[test]
    fn already_the_default_or_refused_by_the_system() {
        // Chosen in the Finder before the setting was switched on: there
        // is nobody to remember, and nothing to set.
        let mut mac = Mac::with(Some("DEV.antnsn.Ferrite"));
        assert_eq!(settle(&mut mac, true, None), Some(Claim::default()));
        assert_eq!(mac.sets, 0);

        // The system says no: no claim, so the next time tries again.
        let mut mac = Mac::with(Some(OTHER));
        mac.refuses = true;
        assert_eq!(settle(&mut mac, true, None), None);
        assert_eq!(mac.handlers(), (Some(OTHER), Some(OTHER)));
    }

    /// The questions the real system is asked, which change nothing. What
    /// opens torrents differs from Mac to Mac; the Finder is on all of them.
    #[test]
    fn the_system_answers_without_being_changed() {
        let before = KINDS.map(|kind| LaunchServices.handler(kind));
        assert!(LaunchServices.installed("com.apple.finder"));
        assert!(!LaunchServices.installed("org.example.no-such-app"));
        assert_eq!(settle(&mut LaunchServices, false, None), None);
        assert_eq!(KINDS.map(|kind| LaunchServices.handler(kind)), before);
    }

    #[test]
    fn a_claim_survives_the_file() {
        let dir = scratch("claim");
        let file = dir.join("default-app.json");
        assert_eq!(Claim::read(&file), None);
        for claim in [Claim { torrent: Some(OTHER.into()), magnet: None }, Claim::default()] {
            claim.write(&file);
            assert_eq!(Claim::read(&file), Some(claim));
        }
        let written: HashMap<String, Value> = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(written.len(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A folder for one test, emptied first.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ferrite-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn tool(program: &str, args: &[&str]) {
        let output = Command::new(program).args(args).output().unwrap();
        assert!(output.status.success(), "{program} {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    }

    /// A small app at `dir/Ferrite.app`, signed ad hoc as `identifier`,
    /// with `version` in a file the signature covers.
    fn make_app(dir: &Path, identifier: &str, version: &str) -> PathBuf {
        let app = dir.join(APP_IN_ASSET);
        let contents = app.join("Contents");
        fs::create_dir_all(contents.join("MacOS")).unwrap();
        fs::create_dir_all(contents.join("Resources")).unwrap();
        fs::copy("/usr/bin/true", contents.join("MacOS").join("Ferrite")).unwrap();
        fs::write(contents.join("Resources").join("version"), version).unwrap();
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>Ferrite</string>
<key>CFBundleIdentifier</key><string>{identifier}</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#
        );
        fs::write(contents.join("Info.plist"), plist).unwrap();
        tool("/usr/bin/codesign", &["--force", "--sign", "-", "--identifier", identifier, &app.to_string_lossy()]);
        app
    }

    fn version_of(app: &Path) -> String {
        fs::read_to_string(app.join("Contents").join("Resources").join("version")).unwrap()
    }

    /// The release file for the app at `app`, made the way the release
    /// workflow makes it.
    fn release_of(app: &Path, zip: &Path) {
        fs::create_dir_all(zip.parent().unwrap()).unwrap();
        tool("/usr/bin/ditto", &["-c", "-k", "--keepParent", &app.to_string_lossy(), &zip.to_string_lossy()]);
    }

    #[test]
    fn an_app_is_known_by_who_signed_it() {
        // Two apps every Mac has, signed by Apple.
        let (calculator, textedit) = (Path::new("/System/Applications/Calculator.app"), Path::new("/System/Applications/TextEdit.app"));
        let requirement = signer_of(calculator).expect("Calculator is signed");
        assert!(requirement.contains("com.apple.calculator") && requirement.contains("anchor apple"), "{requirement}");
        signed_as(calculator, &requirement).unwrap();
        assert!(signed_as(textedit, &requirement).is_err());

        // What `bundle.sh` makes by itself has no signer; nor has a folder.
        let dir = scratch("signer");
        assert_eq!(signer_of(&make_app(&dir, "org.example.adhoc", "1")), None);
        assert_eq!(signer_of(&dir), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The whole of an update, on apps signed ad hoc. Those have no signer,
    /// so here the identifier stands in for one.
    #[test]
    fn a_release_takes_the_place_of_the_app_only_if_it_is_signed_as_asked() {
        let dir = scratch("install");
        let app = make_app(&dir.join("Applications"), "org.example.ferrite", "old");
        let requirement = r#"identifier "org.example.ferrite""#;
        let zip = dir.join("update").join(ASSET);
        let leftovers = || [beside(&app, "update"), beside(&app, "old"), zip.with_file_name("unpacked")].iter().any(|p| p.exists());

        release_of(&make_app(&dir.join("good"), "org.example.ferrite", "new"), &zip);
        install(&zip, &app, requirement).unwrap();
        assert_eq!(version_of(&app), "new");
        signed_as(&app, requirement).unwrap();
        assert!(!leftovers());

        // Changed after it was signed.
        let tampered = make_app(&dir.join("tampered"), "org.example.ferrite", "newer");
        fs::write(tampered.join("Contents").join("Resources").join("version"), "evil").unwrap();
        release_of(&tampered, &zip);
        assert!(install(&zip, &app, requirement).unwrap_err().contains("not signed the way"));

        // Whole, but somebody else's.
        release_of(&make_app(&dir.join("other"), "org.example.other", "theirs"), &zip);
        assert!(install(&zip, &app, requirement).unwrap_err().contains("not signed the way"));

        // Not an app at all.
        fs::write(&zip, "not a zip").unwrap();
        assert!(install(&zip, &app, requirement).is_err());

        assert_eq!(version_of(&app), "new");
        signed_as(&app, requirement).unwrap();
        assert!(!leftovers());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hidden_names_stay_next_to_the_app() {
        let app = Path::new("/Applications/Ferrite.app");
        assert_eq!(beside(app, "update"), Path::new("/Applications/.Ferrite.app.update"));
        assert_eq!(beside(app, "old"), Path::new("/Applications/.Ferrite.app.old"));
    }

    #[test]
    fn two_apps_change_places() {
        // In one step where the volume can, and in steps where it cannot.
        for (name, swap) in [("swap", swap as fn(&Path, &Path) -> Result<(), String>), ("steps", swap_in_steps)] {
            let dir = scratch(name);
            let (app, new) = (dir.join("Ferrite.app"), dir.join(".Ferrite.app.update"));
            let version = |folder: &Path| fs::read_to_string(folder.join("version")).unwrap();
            for (folder, version) in [(&app, "old"), (&new, "new")] {
                fs::create_dir_all(folder).unwrap();
                fs::write(folder.join("version"), version).unwrap();
            }
            swap(&new, &app).unwrap();
            assert_eq!((version(&app), version(&new)), ("new".to_string(), "old".to_string()), "{name}");
            // Nothing to put in its place: the app stays, and nothing is left behind.
            fs::remove_dir_all(&new).unwrap();
            assert!(swap(&new, &app).is_err(), "{name}");
            assert_eq!(version(&app), "new", "{name}");
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "{name}");
            fs::remove_dir_all(&dir).unwrap();
        }
    }
}
