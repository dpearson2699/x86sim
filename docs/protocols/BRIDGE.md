# CoreSimulatorBridge: simctl's device side

With Apple's simulator parts set up, a device runs Apple's own `CoreSimulatorBridge` (from the user's Xcode.xip, core `applesim.rs`: CoreSimulator 1174.21's
`Resources/Platforms/<platform>/usr/libexec/CoreSimulatorBridge`) as its launchd job `com.apple.CoreSimulator.bridge`,
with Apple's plist (`Library/LaunchDaemons/com.apple.CoreSimulator.bridge.plist`: KeepAlive, MachServices
`com.apple.CoreSimulator.host_support`, `.accessibility`, `.SimPasteboardInterface`, `.darwin_notification_bridge`,
`.CoreSimulatorBridge.lifecycle_support`, notifyd launch events). `x86sim ctl mksimdevice` (core mksimdevice.rs) writes it with three
changes: the program path climbed out of the runtime root (as x86Sim's own jobs), `DYLD_FRAMEWORK_PATH` to the
platform's `Library/PrivateFrameworks`, because the Bridge links CoreSimulatorUtilities by its Mac path
(`/Library/Developer/PrivateFrameworks/CoreSimulator.framework/.../CoreSimulatorUtilities`), and its stdout and stderr
to the device's log.

## Without the Bridge: x86Sim's own

Each boot picks the device side of the app commands as it picks the SimulatorHID (core `applesim::bridge`, logged as
`app commands: ...`): Apple's Bridge when its parts are set up for the platform (the binary and its plist), else
x86Sim's own code in the same job, `host/openurl/own.m`. `X86SIM_BRIDGE=auto` (default) | `apple` (only Apple's; without
its parts the app commands fail, saying why) | `own` | `0` (Apple's left out, as before: x86Sim's own) | `standin`
(x86Sim's stand-in for the Bridge itself, below) forces one. The
boot hands its choice to mksimdevice (sim.env's `X86SIM_BRIDGE_USE`, beside `X86SIM_HID_USE`), which adds the Bridge's
job only for Apple's and tells `com.x86sim.openurl` which to use (its `X86SIM_BRIDGE=apple|own|none`). Setting up Xcode
later switches to Apple's at the next boot, without re-creating the device.

x86Sim's own does what the Bridge does inside a Mac's device, through the same system services, with the Bridge's
entitlements: `launch` through FrontBoard's open-application service with the Bridge's debug options (arguments,
environment, stdout / stderr, wait-for-debugger, a payload URL, in the background), `terminate` through FrontBoard,
then RunningBoard, `install` / `uninstall` through InstallCoordination, `listapps` / `get_app_container` / `appinfo`
from LaunchServices' records, `openurl` through FrontBoard to the app that claims the scheme (http / https: Safari),
`push` through UserNotifications, `ui` appearance / content size / contrast through UIKitServices and
libAccessibility, `keychain reset` with `SecItemDeleteAll`, `location` with `CLSimulationManager`. Its answers have the
Bridge path's shape, so the host side reads both the same way. `openurl` waits for the device's answer either way and
fails (with simctl's "Simulator device failed to open <url>.") when nothing opened the URL. Input does not depend on
the Bridge (protocols/SIMHID.md). Known differences (iOS 27.2): x86Sim's own opens a URL in whatever app claims its
scheme, so `prefs:` opens Settings where Apple's Bridge refuses it (LaunchServices error 115); errors are otherwise the
Bridge's (an unclaimed scheme: LSApplicationWorkspaceErrorDomain 115, a missing app: NSPOSIXErrorDomain 3, a push to an
app without notification permission: UNErrorDomain 2003, a content-available-only push: UNErrorDomain 1401).

## The Bridge's client

On a Mac, CoreSimulatorService is the Bridge's client: `-[SimDevice launchApplicationWithID:options:pid:error:]` and
the other simctl operations call CoreSimulator.framework's `host_support_mig_*` stubs. Here `host/openurl/bridge.m`
(inside the device, the `com.x86sim.openurl` job) is that client for `x86sim ctl simctl` (core `simctl.rs`), `x86sim test` (core `xctest/`),
`x86sim ctl devctl` (core `devctl.rs`, `openurl.rs`) and the launcher; their requests (`launch`, `terminate`, `container`, `listapps`, `push`, `openurl`, `location`, `ui`, `keychain`,
`install` / `uninstall` / URL lines) keep their names and answers, and `{"cmd": "bridge", "routine": R, "strings": [],
"ints": [], "object": {}}` is a raw call. `host/pairsimhost` relays a paired watch's `ids_relay_*` requests.

What is written below comes from three sources, marked where it matters: **verified** (read from the Bridge's binary:
its MIG subsystem table, server stubs, constants, selectors and strings; RE for interoperability only, nothing of it is
in the repo), **observed** (on a phone, through `bridge.m`, since PR #116), **inferred** (from names and call shapes,
not confirmed).

## How the Bridge is reached (verified)

- launchd starts it at boot (KeepAlive); it checks in `com.apple.CoreSimulator.host_support` with `bootstrap_check_in`
  (an error is only syslogged: "Error checking in with com.apple.CoreSimulator.host_support service: %d"), makes a
  concurrent dispatch queue of that name (autorelease per work item), a `DISPATCH_SOURCE_TYPE_MACH_RECV` source on the
  port, and its handler calls `dispatch_mig_server(source, 0x1068, demux)`. So requests are served **one at a time**: a
  handler that blocks (a launch waiting for a debugger, FrontBoard's terminate completion that never comes) holds every
  later request.
- `lifecycle_support` is checked in the same way; `accessibility` and `darwin_notification_bridge` are XPC listeners
  (`CSBAccessibilityBridgeManager`, `CSBDarwinNotificationBridgeManager`); `SimPasteboardInterface` is in the plist but
  not referenced by the code. x86Sim uses none of them.
- The notifyd launch events (ringer / volume state, `com.apple.backboardd.safetosetidletimer`, the CarPlay logo and
  audio device notifications) feed its `NotificationManager` (`boot_status`) and `AudioNotificationManager`.
- Clients look `host_support` up in the device's bootstrap (the client side of the handshake is nothing more: no
  registration message; each request carries a MAKE_SEND_ONCE reply port).
- Its entitlements (verified, `__TEXT,__entitlements`): FrontBoard / BackBoard launch and debug applications,
  `frontboard.systemappservices`, `multitasking.termination`, `mobileinstall.allowedSPI` (InstallForLaunchServices,
  UninstallForLaunchServices), `usernotifications.notification-simulator`, `tcc.manager` (+ `tcc.allow` Photos,
  AddressBook), `locationd.authorizeapplications`, `security.delete.all`, `modify-anchor-certificates`, SystemStatus
  `status-bar-overrides` (publisher), `UIKit.status-bar-override-allow`, Pasteboard background / paste-unchecked,
  `accessibility.api`, `QuartzCore.debug`, backlight, `nanoregistry.pairunpairobliterate`,
  `coreservices.canmaplsdatabase`, `clouddocs.spi` (forceSyncContainerID:reply:).

## The wire (MIG subsystem 1000, reply id = request + 100; verified)

A request: the header (COPY_SEND to `host_support`, MAKE_SEND_ONCE reply port), complex with one OOL descriptor when
it carries an object, NDR (absent when there are no arguments: the bare 0x18-byte header), then the inline arguments
in order (strings 0x800 bytes, zero filled; ints 4; u64s and doubles 8, packed at 4-byte alignment), then the OOL's
count. An object is an NSKeyedArchiver secure archive (CoreSimulatorUtilities' `sim_securelyArchivedDataWithRootObject:`;
a standard keyed archive, root key `root`: `bridge.m`'s `archivedDataWithRootObject:requiringSecureCoding:YES` is
accepted, observed).

The server stubs check, in this order: the complex bit as the routine wants it, descriptor count 1, `msgh_size` equal
to the routine's size (below), the descriptor's type byte (OOL) and its size equal to the trailing count (these two
answer MIG_TYPE_ERROR -300), every string NUL-terminated within its 0x800 bytes; any other failure is
MIG_BAD_ARGUMENTS (-304). A routine's handler returns a kern_return: not 0 gives the bare error reply
(`mig_reply_error_t`, 0x24: NDR, RetCode); almost every handler returns 0 and puts its NSError in an object instead.

A reply: plain (header, NDR at 0x18, RetCode at 0x20, then a u64 at 0x24 for `q`, a u32 for `u`) for routines that answer
no object; else complex: the descriptor count, one OOL descriptor per object (flags word 0x01000101: deallocate,
virtual copy, OOL; the memory `vm_allocate`d and given away), NDR, the ints, then each object's count. A nil object is
address 0, size 0 (`obj_to_wire` of nil). `host/simbridge/hswire.h` is this wire in plain C; `tests/simbridge/run.sh`
checks it against the sizes and layouts below.

In the table, in / out: `s` string, `i` int, `q` u64, `d` double, `o` object, `u` (out) u32 in a plain reply.
req = the exact request size, rep = the routine's largest reply (its descriptor's max_reply_msg). One row per routine;
core's test `host_support_tables_agree` checks this table against `hswire.h` and `bridge.m`.

| id | routine | in | out | req | rep |
|---|---|---|---|---|---|
| 1000 | keyboard_layout_set_lang | s | | 0x820 | 36 |
| 1001 | open_url | s | o | 0x820 | 56 |
| 1002 | add_photo | s | o | 0x820 | 56 |
| 1003 | install_app | so | o | 0x838 | 56 |
| 1004 | install_app_with_info | so | oo | 0x838 | 76 |
| 1005 | uninstall_app | so | o | 0x838 | 56 |
| 1006 | launch_app | so | oi | 0x838 | 60 |
| 1007 | darwin_notification_post | s | | 0x820 | 36 |
| 1008 | darwin_notification_set_state | sq | | 0x828 | 36 |
| 1009 | darwin_notification_get_state | s | q | 0x820 | 44 |
| 1010 | icloud_sync | | o | 0x18 | 56 |
| 1011 | list_apps | | oo | 0x18 | 76 |
| 1012 | app_info | s | oo | 0x820 | 76 |
| 1013 | add_video | s | o | 0x820 | 56 |
| 1014 | ids_relay_connect | s | o | 0x820 | 56 |
| 1015 | ids_relay_disconnect | s | o | 0x820 | 56 |
| 1016 | ids_relay_unpair | s | o | 0x820 | 56 |
| 1017 | ids_relay_set_active | s | o | 0x820 | 56 |
| 1018 | ids_relay_remove_unpaired | o | o | 0x38 | 56 |
| 1019 | terminate_app | s | o | 0x820 | 56 |
| 1020 | add_media | o | o | 0x38 | 56 |
| 1021 | boot_status | | oi | 0x18 | 60 |
| 1022 | get_status_bar_overrides | | o | 0x18 | 56 |
| 1023 | set_status_bar_overrides | o | o | 0x38 | 56 |
| 1024 | set_carplay_state | i | o | 0x24 | 56 |
| 1025 | get_user_interface_style | | o | 0x18 | 56 |
| 1026 | set_user_interface_style | o | o | 0x38 | 56 |
| 1027 | send_push_notification | o | o | 0x38 | 56 |
| 1028 | set_privacy_access | ssi | o | 0x1024 | 56 |
| 1029 | reset_privacy_access | ss | o | 0x1020 | 56 |
| 1030 | add_certificate | si | o | 0x824 | 56 |
| 1031 | reset_keychain | | o | 0x18 | 56 |
| 1032 | install_app_data_container | s | o | 0x820 | 56 |
| 1033 | get_increase_contrast_enabled | | o | 0x18 | 56 |
| 1034 | set_increase_contrast_enabled | o | o | 0x38 | 56 |
| 1035 | get_content_size_category | | o | 0x18 | 56 |
| 1036 | set_content_size_category | o | o | 0x38 | 56 |
| 1037 | keyboard_set_enabled | ii | o | 0x28 | 56 |
| 1038 | get_ca_debug_option | i | u | 0x24 | 40 |
| 1039 | set_ca_debug_option | ii | | 0x28 | 36 |
| 1040 | get_available_location_scenarios | | o | 0x18 | 56 |
| 1041 | clear_location | | o | 0x18 | 56 |
| 1042 | set_location_scenario | s | o | 0x820 | 56 |
| 1043 | set_location_scenario_path | s | o | 0x820 | 56 |
| 1044 | set_location_lat_lon | dd | o | 0x30 | 56 |
| 1045 | set_backlight_active | i | o | 0x24 | 56 |
| 1046 | set_location_waypoints | oddd | o | 0x50 | 56 |
| 1047 | is_os_feature_enabled | ss | u | 0x1020 | 40 |
| 1048 | send_signal | ii | o | 0x28 | 56 |
| 1049 | app_icon | so | oo | 0x838 | 76 |
| 1050 | set_dynamic_island_suppressed | i | o | 0x24 | 56 |

(`bridge.m` reads 1038's and 1047's answer as a u64 and so gets no value from their 0x28-byte replies; nothing in
x86Sim calls them.)

## What each routine does in the phone

Errors are NSErrors in the routine's error object unless a RetCode is named; POSIX codes by name (EINVAL 22, ESRCH 3,
EPERM 1, ENOMEM 12, ENOTSUP 45, ENETUNREACH 51, ETIMEDOUT 60). Description / failure reason in quotes.

**Apps**

- `install_app` (1003) / `install_app_with_info` (1004), verified: the path through `+[NSURL URLWithString:]` (nil:
  EINVAL "Failed to install the requested application" / "A valid path was not provided.", recovery suggestion,
  `bundleURL`); `MIInstallOptions` installTargetType 1, developerInstall, userInitiated, `skipWatchAppInstall` from the
  options' `SkipWatchAppInstall`; `+[IXAppInstallCoordinator installApplication:consumeSource:NO options:completion:]`,
  waited for; retried (sleep) while the failure reason contains "Could not access item to be installed at";
  InstallCoordination's error as it comes. With info: `{bundleID, installURL (LSApplicationRecord URL),
  persistentIdentifier}`.
- `uninstall_app` (1005), verified: `+[IXAppInstallCoordinator uninstallAppWithBundleID:requestUserConfirmation:NO
  completion:]`, waited for; its error. The options object is unarchived and logged only.
- `launch_app` (1006), verified: options → FrontBoard's: `environment`, `arguments`, `stdout`, `stderr`,
  `wait_for_debugger` as FBSDebugOptionKey{Environment, Arguments, StandardOutPath, StandardErrorPath, WaitForDebugger}
  in `FBSOpenApplicationOptionKeyDebuggingOptions`; `enableCheckedAllocations` as `__EnableMTE` there; `binpref`
  (CoreSimulatorUtilities' `sim_cpuType`) as `FBSDebugOptionKeyPreferredCPU` (`+[FBSProcessExecutableSlice
  sliceWithType:]`); `payload_url` as `FBSOpenApplicationOptionKeyPayloadURL`; `event_type` `background_fetch` as
  `ActivateForEvent {BackgroundContentFetching: {}}` (anything else: EINVAL "Unrecognized
  SimDeviceLaunchApplicationEventType: %@"); `activate_suspended`; always `PromptUnlockDevice`, `revealIcon` and
  SpringBoard's `DisableWatchdog`. `terminate_running_process`: the terminate below first (its error unless it is
  POSIX 3, nothing running). Each attempt adds the app's LaunchServices `sequenceNumber` and `cacheGUID`
  (`LSApplicationProxy bundleProxyForIdentifier:`) and calls `-[FBSOpenApplicationService
  openApplication:withOptions:completion:]`. Retries: FrontBoard's "application not found" (inferred: a few attempts,
  an app just installed), an LS sequence number mismatch, and errors outside FrontBoard, for up to the
  `LaunchRetryTimeout` default (120 s; `BootRetryTimeout` 120 s and `BootLeeway` 300 s right after boot; defaults
  domain com.apple.CoreSimulatorBridge). Other FrontBoard errors are final (observed: an unknown app gives
  FBSOpenApplicationServiceErrorDomain 4, simctl exits 4). No service: ENETUNREACH "Application launch failed." / "A
  connection to the system service could not be established."; no FBSOpenApplicationOptions: EINVAL; no bundle id:
  EINVAL "Bundle ID not specified in call to launchApplicationWithID:options:error:"; neither pid nor error: ETIMEDOUT.
  The int is the pid.
- `terminate_app` (1019), verified: `-[FBSSystemService terminateApplication:forReason:5 andReport:NO
  withDescription:@"Termination requested by simulator host" completion:^(BOOL, NSError*)]`, waited for without a
  limit; FrontBoard's error, or POSIX 3 "Application termination failed." / "FBSSystemService reported failure without
  an error, possibly because the app is not currently running."; no service: ENETUNREACH. Observed: a stopped app
  answers NSPOSIXErrorDomain 3 "found nothing to terminate" (FrontBoard's), simctl exits 3.
- `open_url` (1001), verified: `-[LSApplicationWorkspace applicationForOpeningResource:]` (logged), then
  `openURL:withOptions:nil error:` (or `openURL:`); LaunchServices' error, or EINVAL without one.
- `list_apps` (1011), verified: `+[LSApplicationRecord enumeratorWithOptions:0x10]` filtered to the apps that are not
  hidden, internal or launch-prohibited; `{bundle id: properties}`, nil error. `app_info` (1012): `-[LSApplicationRecord
  initWithBundleIdentifier:allowPlaceholder:NO error:]`; empty id: EINVAL "Invalid bundle identifier" / "Bundle
  identifier was empty or was not valid UTF-8" (`bundleIdentifierLength`); no record: ESRCH "Application not found" /
  "No application record found for that bundle identifier" (`bundleIdentifier`, `lsErrorDomain`, `lsErrorCode`,
  `lsErrorDescription`). Properties of a record: CFBundleIdentifier, CFBundleExecutable (the executable URL's last
  component), CFBundleName (localizedShortName), CFBundleShortVersionString, CFBundleVersion (exactBundleVersion),
  CFBundleDisplayName (localizedName), ApplicationType, SBAppTags, Path (the bundle's path), Bundle (its URL),
  GroupContainers ({id: URL}), DataContainer, BundleContainer (URLs), IsRemovable, IsAppClip (int), IsFirstParty
  (isSystemApp), IsHidden, IsDeveloperApp, LSApplicationLaunchProhibited (only when true); the code also asks
  isInternal, but no answer on iOS 27.2 has IsInternal (observed). Several of these are the Bridge's own category on
  LSApplicationRecord (verified), not LaunchServices': applicationType from `typeForInstallMachinery` (User, Internal,
  else System; nil: User), isInternal (that type is Internal or the tags have `SBInternalAppTag`), isHidden (the tags
  have `hidden`), isSystemApp (developerType 1 or team identifier 0000000000), isRemovable (`isDeletable`),
  isDeveloperApp (the category's isRemovable: true for installed apps, observed). So list_apps' filter keeps 41 apps
  on a fresh iOS 27.2 phone with two installed (observed).
- `app_icon` (1049), verified: options `preferredWidth`, `preferredHeight`, `preferredScale` (missing: EINVAL with
  Apple's three messages); IconServices `ISIcon` (`initWithURL:` for a path containing "/", else
  `initWithBundleIdentifier:` after an LS record check), `ISImageDescriptor initWithSize:scale:`, `imageForDescriptor:`
  (`prepareImageForDescriptor:` while it is the placeholder), its CGImage as PNG (ImageIO). Answers the PNG data and
  the error.
- `install_app_data_container` (1032), verified: an `.xcappdata` (AppDataInfo.plist naming the app, AppData/) replaces
  the app's data container: containermanagerd `container_create_or_lookup` (a staging container), its contents
  copied, `container_replace`, under a RunningBoard termination assertion on the app. Its errors are POSIX with
  Apple's messages (not a valid package, app not installed, ...).
- `send_push_notification` (1027), verified: `{BundleID, Payload}` (missing: EINVAL "Missing bundle identifier or
  payload"; no `aps`: EINVAL "Notification payload is missing the aps key"); `+[UNNotificationRequest
  requestWithIdentifier:pushPayload:bundleIdentifier:]` (nil: "Failed to allocate UNNotificationRequest") added
  through `-[UNUserNotificationCenter initWithBundleIdentifier:]`, waited for. A content-available payload's background
  launch is the client's (SimDevice; `bridge.m`), not the Bridge's.
- `send_signal` (1048), verified: (pid, signal); signal not in 0..31: EINVAL "Invalid signal number"; pid ≤ 0: EINVAL
  "Invalid process ID"; `kill`'s ESRCH, EINVAL, EPERM with their messages, else errno "Failed to send signal".

**Settings**

- `get` / `set_user_interface_style` (1025 / 1026), verified: UIKitServices `UISUserInterfaceStyleMode` `modeValue` /
  `setModeValue:` (`suggestedAutomaticModeValue` for automatic); `{CurrentStyle: 1 light, 2 dark}`; no key: "Invalid
  request, empty dictionary"; no class: "Runtime does not support userInterfaceStyle".
- `get` / `set_increase_contrast_enabled` (1033 / 1034), verified: `_AXDarkenSystemColors` /
  `_AXSSetDarkenSystemColors`; `{CurrentMode: 1 off, 2 on}`, else "Invalid request, invalid mode". tvOS and watchOS
  answer "Runtime does not support increased contrast" to set.
- `get` / `set_content_size_category` (1035 / 1036), verified: `_AXSCopyPreferredContentSizeCategoryName` (nil: Large)
  / `_AXSSetPreferredContentSizeCategoryName` with `_AXSSetLargeTextUsesExtendedRange`; `{CurrentSizeCategory: 1..12}`
  in simctl's order, else "Invalid request, invalid content size". watchOS: "Runtime does not support dynamic text".
- `reset_keychain` (1031), verified: `SecItemDeleteAll`; an OSStatus as NSOSStatusErrorDomain with
  `SecCopyErrorMessageString` (or "Unknown error %d"). `add_certificate` (1030), verified: the file as DER
  (`SecCertificateCreateWithData`) or PEM (`SecCertificateCreateWithPEM`), else EINVAL "Failed to read certificate" /
  "Certificate is not a supported CER or PEM certificate file"; a root: `SecTrustStoreSetTrustSettings` in the user trust
  store, else `SecItemAdd` of the certificate.
- `set` / `reset_privacy_access` (1028 / 1029), verified: (service, bundle id, granted); `__CoreLocationWhenInUse` /
  `__CoreLocationAlways`: `+[CLLocationManager setAuthorizationStatusByType:forBundleIdentifier:]`; contacts full /
  limited: TCC's `tcc_authorization_record` SPI; others `TCCAccessSetForBundleIdWithOptions`; reset
  `TCCAccessResetForBundleId` / `TCCAccessReset`; `kTCCServiceAll`. EPERM "Failed to set access". (simctl maps its
  service names to these on the host side.)
- Location (1040-1044, 1046), verified: one `CLSimulationManager`. List: `availableScenarios` →
  `[{name, localizedName (localizedNameForScenario:)}]` (observed: `location list` shows the localized names, `run`
  takes them, unknown: "Could not find scenario 'X'", exit 1, host-side). Clear: `clearSimulatedLocations`,
  `stopLocationSimulation`. Scenario: clear, stop, `selectScenario:`(name), start; path: `loadScenarioFromURL:`. Lat /
  lon: stop, clear, `appendSimulatedLocation:`, start. Waypoints: a flat `[lat, lon, lat, lon, ...]` of more than 3
  numbers (else EINVAL "Invalid waypoints"), then distance (`setLocationDistance:` when a positive number), else
  interval (`setLocationInterval:`, default 1 s), speed (`setLocationSpeed:` when positive).
- `keyboard_layout_set_lang` (1000), verified: on the main queue, UIKit's `UIKeyboardInputModeController` /
  `UIKeyboardPreferencesController`: an enabled input mode with the language's prefix, else a supported one;
  `UIKeyboardInputModeGetIdentifierWithKeyboardLayouts`, `saveInputModes:`, `setLanguageAwareInputModeLastUsed:`;
  RetCode 5 (KERN_FAILURE) when none matches. `keyboard_set_enabled` (1037): (attached, type) →
  `GSEventSetHardwareKeyboardAttachedWithCountryCodeAndType(attached, 0, type)` on the main queue.
- Darwin notifications (1007-1009), verified: `notify_post`; `notify_set_state` on a registration kept per name;
  `notify_register_check` / `notify_get_state` / `notify_cancel`. RetCode 0.
- `get` / `set_ca_debug_option` (1038 / 1039), verified: `CARenderServerGetDebugOption(0, option)` /
  `CARenderServerSetDebugOption(0, option, value != 0)`.
- `is_os_feature_enabled` (1047), verified: (feature, domain) → `-[FFConfiguration stateForFeature:domain:]`'s `value`
  == 1.
- `set_dynamic_island_suppressed` (1050), verified: `com.apple.springboard`'s `SBSuppressDynamicIslandCompletely`.
- `icloud_sync` (1010), verified: `notify_post("com.apple.iphonesimulator.triggercloudsync")`; failure:
  CoreSimulatorBridgeiCloudError 1 "iCloud Sync Failure." (inferred: when the post fails).
- `get` / `set_status_bar_overrides` (1022 / 1023), verified: SystemStatus' status-bar-overrides publisher and UIKit's
  raw override data (`UIStatusBarServer getStatusBarOverrideData` / `postStatusBarOverrideData:`), converted to and from
  a dictionary by per-runtime layouts (`CSBStatusBarOverrides_iOS_15`, `_16`, `_16_1`); ENOTSUP "Status bar overrides
  not supported on this platform." elsewhere.
- `set_carplay_state` (1024), verified: CarPlayServices' `CRSSessionController` (soft-linked; missing: EINVAL
  "CarPlayServices is expected to be available on this OS version but isn't.").
- `set_backlight_active` (1045), verified: `CSBBacklightManager` (BacklightServices with SimFramebuffer's display);
  EINVAL "BacklightServices is not supported on this platform. ..." without it.
- `boot_status` (1021), verified calls, inferred values: `BKSWatchdogGetIsAlive(500)`, DataMigration's
  `DMGetMigrationPluginResults` (`DataMigrationPhaseDescription`, `DataMigrationElapsedTime`,
  `DataMigrationPluginDetails`) and whether `com.apple.backboardd.safetosetidletimer` came; the int is a status
  (observed: -1 on a booted phone; its other values unknown).

**Media and pairing**

- `add_photo` / `add_video` (1002 / 1013), `add_media` (1020), verified: PHPhotoLibrary `performChangesAndWait:` with
  `PHAssetChangeRequest` creation requests (Live Photos paired by content identifier: AVFoundation metadata, ImageIO
  maker note), vCards through Contacts (`CNContactVCardSerialization`, `CNSaveRequest`); EINVAL "Provided URL is
  invalid.", ENOMEM "Failed to get access to the Photo library.", EINVAL "File type unsupported.", failures together
  as EINVAL with `ErrorsDictionary`.
- `ids_relay_*` (1014-1018), verified: `IDSSimulatorLocalPairingTransportConnect` / `Disconnect` (UUID string);
  NanoRegistry `unpairWithSimulator:` / `switchToSimulator:` (paired before) / `pairWithSimulator:` (`getPairedDevices`,
  `NRDevicePropertyPairingID`); remove_unpaired unpairs every pairing not in the host's list.

simctl formats: an operation's NSError prints as "An error was encountered processing the command (domain=, code=):",
"Simulator device failed to <verb> <bundle>.", the failure reason, then the Bridge's error as "Underlying error"; simctl
exits with the code (observed).

## x86Sim's stand-in (host/simbridge)

`X86SIM_BRIDGE=standin` (a choice of `applesim::bridge`, recorded as `X86SIM_BRIDGE_USE=standin <program>`) makes
mksimdevice run `host/simbridge/<arm64 dir>/simbridge` (built on Linux by `build/mac-build-arm64-shims.sh simbridge`, all
four platforms) as the job `com.apple.CoreSimulator.bridge` (KeepAlive, MachService `host_support` only) instead of
Apple's Bridge, whether or not Apple's parts are set up; `com.x86sim.openurl` talks to it through `bridge.m`
(`X86SIM_BRIDGE=standin` in its environment: not own.m), as pairsimhost does. Not built for the platform: no app
commands, saying so. It is
written from the interface and the behaviour above, calling the same in-phone services and answering the same objects
and errors, with these differences:

- Requests run concurrently (a receive thread, a concurrent queue, each reply sent when its routine is done): a launch
  waiting for a debugger or a slow terminate does not hold the others. A request object of the wrong shape is
  answered EINVAL (values are read by class; an Objective-C exception in a routine becomes an EINVAL answer, a held
  lock released) instead of ending the process with the requests in it (`tests/simbridge/malformed.sh` on a phone).
  A reply that can't be sent is destroyed from the message itself, as libdispatch's MIG server does.
- Entitlements: Apple's Bridge's own (without its backlight and iCloud Drive ones, routines not done here), plus
  RunningBoard's process-state and terminateprocess for the terminate below. No InstallCoordination overrides: like
  Apple's, it can't uninstall a system app (refused first when LaunchServices says the app can't be deleted).
- `open_url` opens the app that claims the URL through FrontBoard with the URL as payload (LaunchServices' open from a
  launchd job made lsd abort here); no app: LaunchServices' LSApplicationWorkspaceErrorDomain 115, as Apple's Bridge
  answers (observed).
- `terminate_app` answers once RunningBoard no longer has the process (plus up to 1 s for FrontBoard's completion),
  ending it through RunningBoard when FrontBoard has not in 1.5 s; a stopped app gets FrontBoard's POSIX 3 "found
  nothing to terminate" at once. (Apple's Bridge waits for FrontBoard's completion, which on visionOS never comes.)
- `launch_app` also retries an open FrontBoard completes with neither process nor error (it came while FrontBoard
  still ended the app: a terminate and launch in a row), and finds the pid through RunningBoard then.
- `install_app_data_container` holds RunningBoard's termination assertion on the app as the Bridge does, copies the
  package into a staging directory beside the container (with containermanagerd's metadata file) and swaps it in with
  two renames (the Bridge stages through containermanagerd's `container_replace`); a failure before the swap leaves the
  old data. One replacement at a time per app, and the stand-in's launches of that app wait for it.
- Not done, answered with the Bridge's own error for a platform without them: `set_status_bar_overrides` (ENOTSUP;
  get answers no overrides; x86Sim's status bar goes through SystemStatus in `devctl.m`), `set_carplay_state`,
  `set_backlight_active`. `add_media` adds Live Photo halves as separate assets.
- The stand-in asks LaunchServices' record properties directly (records answer NO to `respondsToSelector:` for some
  they have) and reproduces the Bridge's record category above; its list_apps and app_info answers matched Apple's
  field for field on test17 (41 apps).
- `boot_status` answers an empty dictionary (no DataMigration details) and -1 once backboardd's watchdog answers, as
  Apple's Bridge did on a booted phone (observed: -1 with `DataMigrationPhaseDescription`
  kDMMigrationPhaseDescriptionDidFinishWithSuccess; what the int's other values mean is not known).

Still x86Sim's own code inside the device (not yet on the Bridge): privacy (simctl maps its service names to TCC
services on the host side), status bar overrides (the Bridge takes CSBStatusBarOverrides' serialized data), pasteboard
(the Bridge's SimPasteboardInterface is another service), add media, the pairing relay (`host/pairsimhost`), spawn and
the other x86Sim-only requests.

Open (visionOS): FrontBoard's terminate completion never reaches the Bridge here and the Bridge stays blocked in its
terminate handler (every later request hangs), so a visionOS terminate goes to RunningBoard directly (bridge.m) for now.
