// x86Sim: the stand-in's other routines (included by simbridge.m): appearance and accessibility (UIKitServices,
// libAccessibility), location simulation (CoreLocation's CLSimulationManager), privacy (TCC, CoreLocation), keychain and
// certificates (Security), media (Photos, Contacts), the watch pairing relay (IDSSimulatorSupport, NanoRegistry),
// Darwin notifications, keyboard (UIKit, GraphicsServices), Core Animation debug options, feature flags, boot status,
// and the routines answered with Apple's own error where the Bridge's way is not available here.

static void onMain(dispatch_block_t b) {
	if (pthread_main_np()) b();
	else dispatch_sync(dispatch_get_main_queue(), b);
}

// ---- keyboard

// keyboard_layout_set_lang (1000): s language -> RetCode 5 when no keyboard matches. On the main queue: the enabled
// input mode with the language's prefix, else a supported one (made enabled), its identifier with the keyboard layouts
// (UIKeyboardInputModeGetIdentifierWithKeyboardLayouts), saved as the last used language-aware mode.
ROUTINE(keyboard_layout_set_lang) {
	framework(FW("UIKit"));
	NSString* lang = str(a, 0);
	__block BOOL ok = NO;
	onMain(^{
		id ctl = MSG(id, id, SEL)(cls(@"UIKeyboardInputModeController"), sel_getUid("sharedInputModeController"));
		id prefs = MSG(id, id, SEL)(cls(@"UIKeyboardPreferencesController"), sel_getUid("sharedPreferencesController"));
		if (!ctl || !prefs) return;
		NSArray* enabled = MSG(id, id, SEL)(ctl, sel_getUid("enabledInputModeIdentifiers")) ?: @[];
		NSString* match = nil;
		for (NSString* m in enabled) if ([m hasPrefix:lang]) { match = m; break; }
		if (!match)
			for (NSString* m in MSG(id, id, SEL)(ctl, sel_getUid("supportedInputModeIdentifiers")) ?: @[]) if ([m hasPrefix:lang]) { match = m; break; }
		if (!match) { LOG("KEYMAP: Failed to determine iOS keyboard layout for language %s.", lang.UTF8String); return; }
		NSString* (*withLayouts)(NSString*) = dlsym(RTLD_DEFAULT, "UIKeyboardInputModeGetIdentifierWithKeyboardLayouts");
		NSString* mode = withLayouts ? withLayouts(match) : match;
		LOG("KEYMAP: Chose mode=%s from match=%s from language=%s", mode.UTF8String, match.UTF8String, lang.UTF8String);
		if (![enabled containsObject:mode] && [ctl respondsToSelector:sel_getUid("saveInputModes:")])
			MSG(void, id, SEL, id)(ctl, sel_getUid("saveInputModes:"), [enabled arrayByAddingObject:mode]);
		if ([prefs respondsToSelector:sel_getUid("setLanguageAwareInputModeLastUsed:")])
			MSG(void, id, SEL, id)(prefs, sel_getUid("setLanguageAwareInputModeLastUsed:"), mode);
		ok = YES;
	});
	r->kr = ok ? 0 : KERN_FAILURE;
}

// keyboard_set_enabled (1037): i attached, i keyboard type -> o nil. GSEventSetHardwareKeyboardAttachedWithCountryCodeAndType
// (attached, country 0, type) on the main queue.
ROUTINE(keyboard_set_enabled) {
	framework(PF("GraphicsServices"));
	void (*set)(BOOL, unsigned, unsigned char) = dlsym(RTLD_DEFAULT, "GSEventSetHardwareKeyboardAttachedWithCountryCodeAndType");
	const BOOL on = a->i[0] != 0;
	const unsigned char type = (unsigned char)a->i[1];
	if (set) onMain(^{ set(on, 0, type); });
}

// ---- Darwin notifications (1007-1009): notify_post / notify_set_state / notify_get_state

ROUTINE(darwin_notification_post) {
	notify_post(a->s[0]);
}

// a state lives as long as a registration for its name: the Bridge keeps one per name it set
ROUTINE(darwin_notification_set_state) {
	static NSMutableDictionary* tokens;
	static dispatch_queue_t q;
	static dispatch_once_t once;
	dispatch_once(&once, ^{ tokens = [NSMutableDictionary dictionary]; q = dispatch_queue_create("com.x86sim.simbridge.notify", NULL); });
	NSString* name = str(a, 0);
	const uint64_t v = a->q;
	dispatch_sync(q, ^{
		int t;
		if (tokens[name]) t = [tokens[name] intValue];
		else if (notify_register_check(name.UTF8String, &t) == NOTIFY_STATUS_OK) tokens[name] = @(t);
		else return;
		notify_set_state(t, v);
	});
}

ROUTINE(darwin_notification_get_state) {
	int t;
	uint64_t v = 0;
	if (notify_register_check(a->s[0], &t) == NOTIFY_STATUS_OK) {
		notify_get_state(t, &v);
		notify_cancel(t);
	}
	r->value = v;
}

// icloud_sync (1010): -> o error. The sync proxy's trigger notification.
ROUTINE(icloud_sync) {
	if (notify_post("com.apple.iphonesimulator.triggercloudsync") != NOTIFY_STATUS_OK)
		ANSWER(obj0, [NSError errorWithDomain:@"CoreSimulatorBridgeiCloudError" code:1 userInfo:@{ NSLocalizedDescriptionKey: @"iCloud Sync Failure.",
			NSLocalizedFailureReasonErrorKey: @"A connection to the sync proxy could not be established." }]);
}

// ---- media: add_photo (1002) / add_video (1013): s URL -> o error; add_media (1020): o [URL] -> o error

static NSString* mediaKind(NSURL* u) {
	NSString* e = u.pathExtension.lowercaseString;
	if ([@[ @"mov", @"mp4", @"m4v", @"avi", @"3gp" ] containsObject:e]) return @"video";
	if ([@[ @"vcf", @"vcard" ] containsObject:e]) return @"contact";
	if ([@[ @"jpg", @"jpeg", @"png", @"heic", @"heif", @"gif", @"tif", @"tiff", @"bmp", @"webp", @"dng", @"raw" ] containsObject:e]) return @"photo";
	return nil;
}

// PHPhotoLibrary performChangesAndWait: with +[PHAssetChangeRequest creationRequestForAssetFrom{Image,Video}AtFileURL:]
static NSError* addAssets(NSArray<NSURL*>* urls, NSArray<NSString*>* kinds) {
	framework(FW("Photos"));
	id lib = MSG(id, id, SEL)(cls(@"PHPhotoLibrary"), sel_getUid("sharedPhotoLibrary"));
	if (!lib) return [NSError errorWithDomain:NSPOSIXErrorDomain code:ENOMEM userInfo:@{ NSLocalizedDescriptionKey: @"Failed to get access to the Photo library." }];
	NSError* err = nil;
	BOOL ok = MSG(BOOL, id, SEL, id, NSError* __autoreleasing*)(lib, sel_getUid("performChangesAndWait:error:"), ^{
		for (NSUInteger k = 0; k < urls.count; k++) {
			LOG("Adding media asset -- URL: %s, type: %s", urls[k].absoluteString.UTF8String, kinds[k].UTF8String);
			MSG(id, id, SEL, id)(cls(@"PHAssetChangeRequest"), sel_getUid([kinds[k] isEqual:@"video"] ?
				"creationRequestForAssetFromVideoAtFileURL:" : "creationRequestForAssetFromImageAtFileURL:"), urls[k]);
		}
	}, &err);
	if (!ok) LOG("add_media failed: performChangesAndWait:error: returned %s", err.description.UTF8String);
	return ok ? nil : err;
}

static NSURL* mediaURL(NSString* s) {
	return [s hasPrefix:@"/"] ? [NSURL fileURLWithPath:s] : [NSURL URLWithString:s];
}

static void addOne(hs_args* a, answer* r, NSMutableArray* keep, NSString* kind) {
	NSURL* u = mediaURL(str(a, 0));
	if (!u) { ANSWER(obj0, [NSError errorWithDomain:NSPOSIXErrorDomain code:EINVAL userInfo:@{ NSLocalizedDescriptionKey: @"Provided URL is invalid." }]); return; }
	ANSWER(obj0, addAssets(@[ u ], @[ kind ]));
}
ROUTINE(add_photo) { addOne(a, r, keep, @"photo"); }
ROUTINE(add_video) { addOne(a, r, keep, @"video"); }

// contacts: CNContactVCardSerialization's contacts added through a CNSaveRequest
static NSError* addContacts(NSURL* u) {
	framework(FW("Contacts"));
	NSError* e = nil;
	NSData* d = [NSData dataWithContentsOfURL:u options:0 error:&e];
	NSArray* contacts = d ? MSG(id, id, SEL, id, NSError* __autoreleasing*)(cls(@"CNContactVCardSerialization"), sel_getUid("contactsWithData:error:"), d, &e) : nil;
	if (!contacts) return e ?: posixError(EINVAL, @"add_contact failed", nil);
	id store = [cls(@"CNContactStore") new];
	id save = [cls(@"CNSaveRequest") new];
	if (!store) return posixError(ENOMEM, @"Failed to connect to the Contacts store.", nil);
	if (!save) return posixError(ENOMEM, @"Failed to create a save request for the Contact.", nil);
	for (id c in contacts) MSG(void, id, SEL, id, id)(save, sel_getUid("addContact:toContainerWithIdentifier:"), [c mutableCopy], nil);
	return MSG(BOOL, id, SEL, id, NSError* __autoreleasing*)(store, sel_getUid("executeSaveRequest:error:"), save, &e) ? nil : e;
}

// add_media: the photos, videos and contacts in one go; an unsupported file is POSIX 22 "File type unsupported.", and
// failures are one POSIX 22 with ErrorsDictionary {URL: error}. (Not done: Live Photos, an image and a video sharing a
// content identifier added as one asset.)
ROUTINE(add_media) {
	id o = unarchive(a);
	NSArray* items = [o isKindOfClass:NSArray.class] ? o : [o isKindOfClass:NSURL.class] || [o isKindOfClass:NSString.class] ? @[ o ] : @[];
	NSMutableDictionary* errors = [NSMutableDictionary dictionary];
	NSMutableArray* urls = [NSMutableArray array], *kinds = [NSMutableArray array];
	for (id it in items) {
		NSURL* u = [it isKindOfClass:NSURL.class] ? it : [it isKindOfClass:NSString.class] ? mediaURL(it) : nil;
		NSString* kind = u ? mediaKind(u) : nil;
		NSString* key = [it description];
		if (!kind) { errors[key] = posixError(EINVAL, @"File type unsupported.", nil); continue; }
		if ([kind isEqual:@"contact"]) { NSError* e = addContacts(u); if (e) errors[key] = e; continue; }
		[urls addObject:u];
		[kinds addObject:kind];
	}
	if (urls.count) {
		NSError* e = addAssets(urls, kinds);
		if (e) for (NSURL* u in urls) errors[u.absoluteString] = e;
	}
	if (errors.count) ANSWER(obj0, [NSError errorWithDomain:NSPOSIXErrorDomain code:EINVAL userInfo:@{ @"ErrorsDictionary": errors }]);
}

// ---- the watch pairing relay (1014-1018): IDSSimulatorSupport's local pairing transport, NanoRegistry's pairings

typedef void (^Completion)(NSError*);
static NSError* waitCall(void (^call)(Completion), int secs) {
	dispatch_semaphore_t s = dispatch_semaphore_create(0);
	__block NSError* e = nil;
	call(^(NSError* err) { e = err; dispatch_semaphore_signal(s); });
	if (dispatch_semaphore_wait(s, dispatch_time(DISPATCH_TIME_NOW, (int64_t)secs * NSEC_PER_SEC)))
		return [NSError errorWithDomain:NSPOSIXErrorDomain code:ETIMEDOUT userInfo:nil];
	return e;
}
static id registry(void) {
	framework(PF("NanoRegistry"));
	return MSG(id, id, SEL)(cls(@"NRPairedDeviceRegistry"), sel_getUid("sharedInstance"));
}
static NSString* pairingIDKey(void) { return constant("NRDevicePropertyPairingID", @"pairingID"); }
static NSArray* pairedIDs(id reg) {
	NSMutableArray* r = [NSMutableArray array];
	for (id dev in MSG(id, id, SEL)(reg, sel_getUid("getPairedDevices")) ?: @[]) {
		id u = MSG(id, id, SEL, id)(dev, sel_getUid("valueForProperty:"), pairingIDKey());
		if (u) [r addObject:u];
	}
	return r;
}
static NSError* nrCall(const char* sel, id reg, NSUUID* u) {
	dispatch_queue_t q = dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0);
	return waitCall(^(Completion k) { MSG(void, id, SEL, id, id, id)(reg, sel_getUid(sel), u, q, k); }, 300);
}
static NSError* relayError(const char* what, NSString* msg) {
	return [NSError errorWithDomain:NSPOSIXErrorDomain code:EINVAL userInfo:@{ NSLocalizedDescriptionKey: [NSString stringWithFormat:@"%s: %@", what, msg] }];
}
static NSUUID* uuidArg(hs_args* a) { return [[NSUUID alloc] initWithUUIDString:str(a, 0)]; }

static void idsTransport(hs_args* a, answer* r, NSMutableArray* keep, const char* fn, const char* what) {
	void* ids = framework(PF("IDSSimulatorSupport"));
	void (*call)(NSUUID*, Completion, dispatch_queue_t) = ids ? dlsym(ids, fn) : NULL;
	NSUUID* u = uuidArg(a);
	LOG("%s %s", what, a->s[0]);
	if (!u) { ANSWER(obj0, relayError(what, @"not a UUID")); return; }
	if (!call) { ANSWER(obj0, relayError(what, @"no IDSSimulatorSupport")); return; }
	dispatch_queue_t q = dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0);
	ANSWER(obj0, waitCall(^(Completion k) { call(u, k, q); }, 60));
}
ROUTINE(ids_relay_connect) { idsTransport(a, r, keep, "IDSSimulatorLocalPairingTransportConnect", "ids_relay_connect"); }
ROUTINE(ids_relay_disconnect) { idsTransport(a, r, keep, "IDSSimulatorLocalPairingTransportDisconnect", "ids_relay_disconnect"); }

ROUTINE(ids_relay_unpair) {
	NSUUID* u = uuidArg(a);
	id reg = registry();
	if (!u || !reg) { ANSWER(obj0, relayError("ids_relay_unpair", u ? @"no NanoRegistry" : @"not a UUID")); return; }
	ANSWER(obj0, nrCall("unpairWithSimulator:withQueue:withCompletion:", reg, u));
}

// the peer becomes the active pair: nothing when it is, switched to when it paired before, else paired
ROUTINE(ids_relay_set_active) {
	NSUUID* u = uuidArg(a);
	id reg = registry();
	if (!u || !reg) { ANSWER(obj0, relayError("ids_relay_set_active", u ? @"no NanoRegistry" : @"not a UUID")); return; }
	id act = MSG(id, id, SEL)(reg, sel_getUid("getActivePairedDevice"));
	if ([MSG(id, id, SEL, id)(act, sel_getUid("valueForProperty:"), pairingIDKey()) isEqual:u]) return;
	const BOOL before = [pairedIDs(reg) containsObject:u];
	LOG("%s %s", a->s[0], before ? "has previously paired.  Switching." : "has not previously paired. Pairing.");
	ANSWER(obj0, nrCall(before ? "switchToSimulator:withQueue:withCompletion:" : "pairWithSimulator:withQueue:withCompletion:", reg, u));
}

// o the host's pairs (UUIDs or their strings): every pairing in the phone not among them is unpaired; failures as
// one error with "Errors"
ROUTINE(ids_relay_remove_unpaired) {
	id o = unarchive(a);
	id reg = registry();
	if (!reg) { ANSWER(obj0, relayError("ids_relay_remove_unpaired", @"no NanoRegistry")); return; }
	NSMutableArray* host = [NSMutableArray array];
	for (id x in [o isKindOfClass:NSArray.class] || [o isKindOfClass:NSSet.class] ? o : @[]) {
		NSUUID* u = [x isKindOfClass:NSUUID.class] ? x : [x isKindOfClass:NSString.class] ? [[NSUUID alloc] initWithUUIDString:x] : nil;
		if (u) [host addObject:u];
	}
	NSArray* sim = pairedIDs(reg);
	NSMutableArray* gone = [NSMutableArray array], *errors = [NSMutableArray array];
	for (NSUUID* u in sim) if (![host containsObject:u]) [gone addObject:u];
	LOG("remove unpaired: host %s, sim %s, unpair %s", host.description.UTF8String, sim.description.UTF8String, gone.description.UTF8String);
	for (NSUUID* u in gone) {
		NSError* e = nrCall("unpairWithSimulator:withQueue:withCompletion:", reg, u);
		if (e) [errors addObject:e];
	}
	if (errors.count == 1) ANSWER(obj0, errors[0]);
	else if (errors.count) ANSWER(obj0, [NSError errorWithDomain:NSPOSIXErrorDomain code:EIO
		userInfo:@{ NSLocalizedDescriptionKey: @"Errors encountered for multiple photo additions.", @"Errors": errors }]);
}

// ---- boot_status (1021): -> o {DataMigration...}, i status

// The Bridge asks backboardd's watchdog (BKSWatchdogGetIsAlive, 500 ms), DataMigration's plugin results and whether
// com.apple.backboardd.safetosetidletimer came; on a booted phone it answered -1 (observed) with the migration details.
// Here: -1 once the watchdog answers, else 1 (inferred: not booted yet), without the DataMigration details.

ROUTINE(boot_status) {
	BOOL (*alive)(unsigned) = dlsym(framework(PF("BackBoardServices")), "BKSWatchdogGetIsAlive");
	ANSWER(obj0, [NSDictionary dictionary]);
	r->i = !alive || alive(500) ? -1 : 1;
}

// ---- status bar (1022, 1023)

// The Bridge reads and writes UIKit's raw status bar override data (UIStatusBarServer getStatusBarOverrideData /
// postStatusBarOverrideData:) through per-runtime layouts (iOS 15, 16, 16.1) of a dictionary it is sent. That layout
// is not reproduced: x86Sim's status bar overrides go through SystemStatus (host/openurl/devctl.m). get answers no
// overrides; set answers the Bridge's own error for a platform without them (POSIX 45).
ROUTINE(get_status_bar_overrides) {
	ANSWER(obj0, @{});
}
ROUTINE(set_status_bar_overrides) {
	ANSWER(obj0, posixError(ENOTSUP, @"Status bar overrides not supported on this platform.", nil));
}

// ---- set_carplay_state (1024): i active -> o error

// CarPlayServices' CRSSessionController (soft-linked); not done here: Apple's error when the framework is missing,
// ENOTSUP otherwise.
ROUTINE(set_carplay_state) {
	if (!framework(PF("CarPlayServices")) || !cls(@"CRSSessionController")) {
		ANSWER(obj0, posixError(EINVAL, @"CarPlayServices is expected to be available on this OS version but isn't.", nil));
		return;
	}
	ANSWER(obj0, posixError(ENOTSUP, @"CarPlayServices controller couldn't be created.", @"x86Sim's CoreSimulatorBridge stand-in does not drive CarPlay"));
}

// ---- appearance (1025, 1026): {CurrentStyle: 1 light, 2 dark}; UIKitServices' UISUserInterfaceStyleMode

static id styleMode(void) {
	static id m;
	static dispatch_once_t once;
	dispatch_once(&once, ^{
		framework(PF("UIKitServices"));
		Class c = cls(@"UISUserInterfaceStyleMode");
		if (c) m = [alloc_(@"UISUserInterfaceStyleMode") initWithDelegate:nil];
	});
	return m;
}

ROUTINE(get_user_interface_style) {
	id m = styleMode();
	ANSWER(obj0, @{ @"CurrentStyle": @(m ? MSG(long, id, SEL)(m, sel_getUid("modeValue")) : 0) });
}

ROUTINE(set_user_interface_style) {
	NSDictionary* o = unarchive(a);
	id m = styleMode();
	if (!m) { ANSWER(obj0, posixError(ENOTSUP, @"Runtime does not support userInterfaceStyle", nil)); return; }
	if (![o isKindOfClass:NSDictionary.class] || !number(o[@"CurrentStyle"])) { ANSWER(obj0, posixError(EINVAL, @"Invalid request, empty dictionary", nil)); return; }
	long v = [o[@"CurrentStyle"] integerValue];
	// automatic (100 in UIUserInterfaceStyleMode): what the system suggests now
	if (v == 100 && [m respondsToSelector:sel_getUid("suggestedAutomaticModeValue")]) v = MSG(long, id, SEL)(m, sel_getUid("suggestedAutomaticModeValue"));
	MSG(void, id, SEL, long)(m, sel_getUid("setModeValue:"), v);
}

// ---- accessibility (1033-1036): libAccessibility

static void* ax(void) {
	static void* h;
	if (!h) h = dlopen("/usr/lib/libAccessibility.dylib", RTLD_NOW);
	return h;
}

// {CurrentMode: 1 off, 2 on}: _AXDarkenSystemColors / _AXSSetDarkenSystemColors
ROUTINE(get_increase_contrast_enabled) {
	unsigned char (*get)(void) = dlsym(ax(), "_AXDarkenSystemColors");
	ANSWER(obj0, @{ @"CurrentMode": @(get && get() ? 2 : 1) });
}

ROUTINE(set_increase_contrast_enabled) {
	NSDictionary* o = unarchive(a);
	void (*set)(unsigned char) = dlsym(ax(), "_AXSSetDarkenSystemColors");
	if (!set) { ANSWER(obj0, posixError(ENOTSUP, @"Runtime does not support increased contrast", nil)); return; }
	if (![o isKindOfClass:NSDictionary.class] || !o[@"CurrentMode"]) { ANSWER(obj0, posixError(EINVAL, @"Invalid request, empty dictionary", nil)); return; }
	const long v = [number(o[@"CurrentMode"]) integerValue];
	if (v != 1 && v != 2) { ANSWER(obj0, posixError(EINVAL, @"Invalid request, invalid mode", nil)); return; }
	set(v == 2);
}

// {CurrentSizeCategory: 1..12}, simctl's order (extra-small ... accessibility-extra-extra-extra-large):
// _AXSCopyPreferredContentSizeCategoryName (nil: large) / _AXSSetPreferredContentSizeCategoryName, with
// _AXSSetLargeTextUsesExtendedRange for the accessibility sizes
static NSArray* sizeCategories(void) {
	return @[ @"UICTContentSizeCategoryXS", @"UICTContentSizeCategoryS", @"UICTContentSizeCategoryM", @"UICTContentSizeCategoryL",
		@"UICTContentSizeCategoryXL", @"UICTContentSizeCategoryXXL", @"UICTContentSizeCategoryXXXL",
		@"UICTContentSizeCategoryAccessibilityM", @"UICTContentSizeCategoryAccessibilityL", @"UICTContentSizeCategoryAccessibilityXL",
		@"UICTContentSizeCategoryAccessibilityXXL", @"UICTContentSizeCategoryAccessibilityXXXL" ];
}

ROUTINE(get_content_size_category) {
	CFStringRef (*copy)(void) = dlsym(ax(), "_AXSCopyPreferredContentSizeCategoryName");
	NSString* v = copy ? CFBridgingRelease(copy()) : nil;
	NSUInteger k = [sizeCategories() indexOfObject:v ?: @"UICTContentSizeCategoryL"];
	ANSWER(obj0, @{ @"CurrentSizeCategory": @(k == NSNotFound ? 4 : k + 1) });
}

ROUTINE(set_content_size_category) {
	NSDictionary* o = unarchive(a);
	void (*set)(CFStringRef) = dlsym(ax(), "_AXSSetPreferredContentSizeCategoryName");
	void (*extended)(unsigned char) = dlsym(ax(), "_AXSSetLargeTextUsesExtendedRange");
	if (!set) { ANSWER(obj0, posixError(ENOTSUP, @"Runtime does not support dynamic text", nil)); return; }
	if (![o isKindOfClass:NSDictionary.class] || !o[@"CurrentSizeCategory"]) { ANSWER(obj0, posixError(EINVAL, @"Invalid request, empty dictionary", nil)); return; }
	const long v = [number(o[@"CurrentSizeCategory"]) integerValue];
	if (v < 1 || v > 12) { ANSWER(obj0, posixError(EINVAL, @"Invalid request, invalid content size", nil)); return; }
	if (extended) extended(v >= 8);
	set((__bridge CFStringRef)sizeCategories()[v - 1]);
}

// ---- privacy (1028, 1029): s service (a TCC service, kTCCServiceAll, __CoreLocationWhenInUse / __CoreLocationAlways),
// s bundle id, (i granted) -> o error

static void* tcc(void) {
	static void* h;
	if (!h) h = framework(PF("TCC"));
	return h;
}

// contacts' full / limited access are AddressBook with an auth value (TCC's v2 records)
static NSString* tccService(NSString* s) {
	return [s isEqual:@"kTCCServiceContactsFull"] || [s isEqual:@"kTCCServiceContactsLimited"] ? @"kTCCServiceAddressBook" : s;
}

static NSError* locationAccess(NSString* bid, int status) {
	framework(FW("CoreLocation"));
	Class c = cls(@"CLLocationManager");
	SEL set = sel_getUid("setAuthorizationStatusByType:forBundleIdentifier:");
	if (![c respondsToSelector:set]) return posixError(ENOTSUP, @"Failed to set access", @"no CLLocationManager authorization SPI");
	MSG(void, id, SEL, int, id)(c, set, status, bid);
	return nil;
}

ROUTINE(set_privacy_access) {
	NSString* svc = str(a, 0), *bid = str(a, 1);
	const BOOL grant = a->i[0] != 0;
	// CLAuthorizationStatus: 2 denied, 3 always, 4 when in use
	if ([svc isEqual:@"__CoreLocationAlways"] || [svc isEqual:@"__CoreLocationWhenInUse"]) {
		ANSWER(obj0, locationAccess(bid, !grant ? 2 : [svc isEqual:@"__CoreLocationAlways"] ? 3 : 4));
		return;
	}
	int (*setOpts)(CFStringRef, CFStringRef, Boolean, CFDictionaryRef) = dlsym(tcc(), "TCCAccessSetForBundleIdWithOptions");
	int (*setf)(CFStringRef, CFStringRef, Boolean) = dlsym(tcc(), "TCCAccessSetForBundleId");
	if (!setOpts && !setf) { ANSWER(obj0, posixError(ENOTSUP, @"Failed to set access", @"no TCC SPI")); return; }
	NSArray* svcs = [svc isEqual:@"kTCCServiceAll"] ? @[ @"kTCCServiceCalendar", @"kTCCServiceAddressBook", @"kTCCServicePhotos",
		@"kTCCServicePhotosAdd", @"kTCCServiceMediaLibrary", @"kTCCServiceMicrophone", @"kTCCServiceMotion", @"kTCCServiceReminders",
		@"kTCCServiceSiri", @"kTCCServiceCamera", @"kTCCServiceWillow" ] : @[ svc ];
	for (NSString* s in svcs) {
		// auth_value 0 denied, 2 allowed, 3 limited
		const int val = !grant ? 0 : [s isEqual:@"kTCCServiceContactsLimited"] ? 3 : 2;
		int ok = setOpts ? setOpts((__bridge CFStringRef)tccService(s), (__bridge CFStringRef)bid, grant, (__bridge CFDictionaryRef)@{ @"auth_value": @(val) })
			: setf((__bridge CFStringRef)tccService(s), (__bridge CFStringRef)bid, grant);
		if (!ok) { ANSWER(obj0, posixError(EPERM, @"Failed to set access", nil)); return; }
	}
}

ROUTINE(reset_privacy_access) {
	NSString* svc = str(a, 0), *bid = str(a, 1);
	if ([svc isEqual:@"__CoreLocationAlways"] || [svc isEqual:@"__CoreLocationWhenInUse"]) {
		ANSWER(obj0, locationAccess(bid, 0));
		return;
	}
	int (*resetf)(CFStringRef, CFStringRef) = dlsym(tcc(), "TCCAccessResetForBundleId");
	int (*resetAll)(CFStringRef) = dlsym(tcc(), "TCCAccessReset");
	if (!resetf || !resetAll) { ANSWER(obj0, posixError(ENOTSUP, @"Failed to reset access", @"no TCC SPI")); return; }
	CFStringRef s = (__bridge CFStringRef)tccService(svc);
	int ok = bid.length ? resetf(s, (__bridge CFStringRef)bid) : resetAll(s);
	if (!ok) ANSWER(obj0, posixError(EPERM, @"Failed to reset access", nil));
}

// ---- keychain (1030, 1031): Security

static NSError* osStatusError(int st) {
	CFStringRef (*msg)(int, void*) = dlsym(RTLD_DEFAULT, "SecCopyErrorMessageString");
	NSString* d = msg ? CFBridgingRelease(msg(st, NULL)) : nil;
	return [NSError errorWithDomain:NSOSStatusErrorDomain code:st userInfo:@{ NSLocalizedDescriptionKey: d ?: [NSString stringWithFormat:@"Unknown error %d", st] }];
}

// reset_keychain: -> o error. SecItemDeleteAll (entitlement com.apple.private.security.delete.all)
ROUTINE(reset_keychain) {
	framework(FW("Security"));
	int (*deleteAll)(void) = dlsym(RTLD_DEFAULT, "SecItemDeleteAll");
	if (!deleteAll) { ANSWER(obj0, osStatusError(-4 /* errSecUnimplemented */)); return; }
	const int st = deleteAll();
	if (st) ANSWER(obj0, osStatusError(st));
}

// add_certificate: s path, i as a trusted root -> o error. A DER (CER) or PEM certificate: a root's trust settings in
// the user trust store (SecTrustStoreSetTrustSettings), else the certificate added to the keychain (SecItemAdd)
ROUTINE(add_certificate) {
	framework(FW("Security"));
	NSString* path = str(a, 0);
	const BOOL root = a->i[0] != 0;
	NSError* e = nil;
	NSData* d = [NSData dataWithContentsOfFile:path options:0 error:&e];
	if (!d) { ANSWER(obj0, e ?: posixError(ENOENT, @"Failed to read certificate", nil)); return; }
	void* (*fromData)(CFAllocatorRef, CFDataRef) = dlsym(RTLD_DEFAULT, "SecCertificateCreateWithData");
	void* (*fromPEM)(CFAllocatorRef, CFDataRef) = dlsym(RTLD_DEFAULT, "SecCertificateCreateWithPEM");
	void* cert = fromData ? fromData(kCFAllocatorDefault, (__bridge CFDataRef)d) : NULL;
	if (!cert && fromPEM) cert = fromPEM(kCFAllocatorDefault, (__bridge CFDataRef)d);
	if (!cert) { ANSWER(obj0, posixError(EINVAL, @"Failed to read certificate", @"Certificate is not a supported CER or PEM certificate file")); return; }
	int st;
	if (root) {
		void* (*store)(int) = dlsym(RTLD_DEFAULT, "SecTrustStoreForDomain");
		int (*setTrust)(void*, void*, CFTypeRef) = dlsym(RTLD_DEFAULT, "SecTrustStoreSetTrustSettings");
		st = store && setTrust ? setTrust(store(0 /* kSecTrustStoreDomainUser */), cert, NULL) : -4;
	} else {
		int (*add)(CFDictionaryRef, CFTypeRef*) = dlsym(RTLD_DEFAULT, "SecItemAdd");
		CFStringRef* kClass = dlsym(RTLD_DEFAULT, "kSecClass"), *kCert = dlsym(RTLD_DEFAULT, "kSecClassCertificate"), *kRef = dlsym(RTLD_DEFAULT, "kSecValueRef");
		st = add && kClass && kCert && kRef ? add((__bridge CFDictionaryRef)@{ (__bridge id)*kClass: (__bridge id)*kCert, (__bridge id)*kRef: (__bridge id)cert }, NULL) : -4;
	}
	CFRelease(cert);
	if (st) ANSWER(obj0, osStatusError(st));
}

// ---- Core Animation debug options (1038, 1039): CARenderServerGetDebugOption / SetDebugOption on the main server

ROUTINE(get_ca_debug_option) {
	framework(FW("QuartzCore"));
	unsigned (*get)(mach_port_t, int) = dlsym(RTLD_DEFAULT, "CARenderServerGetDebugOption");
	r->value = get ? get(0, a->i[0]) : 0;
}

ROUTINE(set_ca_debug_option) {
	framework(FW("QuartzCore"));
	void (*set)(mach_port_t, int, BOOL) = dlsym(RTLD_DEFAULT, "CARenderServerSetDebugOption");
	if (set) set(0, a->i[0], a->i[1] != 0);
}

// ---- location (1040-1044, 1046): CLSimulationManager (locationd's com.apple.locationd.simulation), one per process

static id simManager(void) {
	static id m;
	static dispatch_once_t once;
	dispatch_once(&once, ^{
		framework(FW("CoreLocation"));
		m = [cls(@"CLSimulationManager") new];
	});
	return m;
}
static NSLock* locationLock(void) {
	static NSLock* l;
	static dispatch_once_t once;
	dispatch_once(&once, ^{ l = [NSLock new]; });
	return l;
}
#define LOCATION(...) do { id m = simManager(); [locationLock() lock]; @try { __VA_ARGS__; } @finally { [locationLock() unlock]; } } while (0)

// -> o [{name, localizedName}]: availableScenarios and localizedNameForScenario:
ROUTINE(get_available_location_scenarios) {
	NSMutableArray* list = [NSMutableArray array];
	LOCATION({
		for (id s in MSG(id, id, SEL)(m, sel_getUid("availableScenarios")) ?: @[]) {
			id n = [m respondsToSelector:sel_getUid("localizedNameForScenario:")] ? MSG(id, id, SEL, id)(m, sel_getUid("localizedNameForScenario:"), s) : nil;
			[list addObject:@{ @"name": s, @"localizedName": n ?: [s description] }];
		}
	});
	ANSWER(obj0, list);
}

ROUTINE(clear_location) {
	LOCATION({
		MSG(void, id, SEL)(m, sel_getUid("clearSimulatedLocations"));
		MSG(void, id, SEL)(m, sel_getUid("stopLocationSimulation"));
	});
}

// s a scenario's name (get_available_location_scenarios' "name")
ROUTINE(set_location_scenario) {
	NSString* s = str(a, 0);
	LOCATION({
		MSG(void, id, SEL)(m, sel_getUid("clearSimulatedLocations"));
		MSG(void, id, SEL)(m, sel_getUid("stopLocationSimulation"));
		MSG(void, id, SEL, id)(m, sel_getUid("selectScenario:"), s);
		MSG(void, id, SEL)(m, sel_getUid("startLocationSimulation"));
	});
}

// s a GPX file's URL
ROUTINE(set_location_scenario_path) {
	NSString* s = str(a, 0);
	NSURL* u = [s hasPrefix:@"/"] ? [NSURL fileURLWithPath:s] : [NSURL URLWithString:s];
	LOCATION({
		MSG(void, id, SEL)(m, sel_getUid("clearSimulatedLocations"));
		MSG(void, id, SEL)(m, sel_getUid("stopLocationSimulation"));
		MSG(void, id, SEL, id)(m, sel_getUid("loadScenarioFromURL:"), u);
		MSG(void, id, SEL)(m, sel_getUid("startLocationSimulation"));
	});
}

// d latitude, d longitude
ROUTINE(set_location_lat_lon) {
	id loc = [alloc_(@"CLLocation") initWithLatitude:a->d[0] longitude:a->d[1]];
	LOCATION({
		MSG(void, id, SEL)(m, sel_getUid("stopLocationSimulation"));
		MSG(void, id, SEL)(m, sel_getUid("clearSimulatedLocations"));
		MSG(void, id, SEL, id)(m, sel_getUid("appendSimulatedLocation:"), loc);
		MSG(void, id, SEL)(m, sel_getUid("startLocationSimulation"));
	});
}

// o [lat, lon, lat, lon, ...] (at least two points), d distance, d interval, d speed: an update every `distance` m
// when that is a positive number, else every `interval` s (else 1 s), moving at `speed` m/s when given
static BOOL positive(double v) { return v > 0 && isnormal(v); }
ROUTINE(set_location_waypoints) {
	NSArray* p = unarchive(a);
	BOOL numbers = [p isKindOfClass:NSArray.class];
	for (id x in numbers ? p : @[]) numbers = numbers && number(x);
	if (!numbers || p.count <= 3) {
		ANSWER(obj0, [NSError errorWithDomain:NSPOSIXErrorDomain code:EINVAL userInfo:@{ NSLocalizedDescriptionKey: @"Invalid waypoints" }]);
		return;
	}
	const double distance = a->d[0], interval = a->d[1], speed = a->d[2];
	LOCATION({
		MSG(void, id, SEL)(m, sel_getUid("stopLocationSimulation"));
		MSG(void, id, SEL)(m, sel_getUid("clearSimulatedLocations"));
		if (positive(distance)) MSG(void, id, SEL, double)(m, sel_getUid("setLocationDistance:"), distance);
		else MSG(void, id, SEL, double)(m, sel_getUid("setLocationInterval:"), positive(interval) ? interval : 1.0);
		if (positive(speed)) MSG(void, id, SEL, double)(m, sel_getUid("setLocationSpeed:"), speed);
		for (NSUInteger k = 0; k + 1 < p.count; k += 2) {
			id loc = [alloc_(@"CLLocation") initWithLatitude:[p[k] doubleValue] longitude:[p[k + 1] doubleValue]];
			MSG(void, id, SEL, id)(m, sel_getUid("appendSimulatedLocation:"), loc);
		}
		MSG(void, id, SEL)(m, sel_getUid("startLocationSimulation"));
	});
}

// ---- set_backlight_active (1045): i -> o error

// The Bridge's CSBBacklightManager drives BacklightServices through SimFramebuffer's display; not done here: the
// Bridge's own answer for a platform without it.
ROUTINE(set_backlight_active) {
	ANSWER(obj0, posixError(EINVAL, [NSString stringWithFormat:@"BacklightServices is not supported on this platform. Unable to set backlight active to `%d`", a->i[0]], nil));
}

// ---- is_os_feature_enabled (1047): s feature, s domain -> u32 1 when FeatureFlags has it enabled

ROUTINE(is_os_feature_enabled) {
	framework(PF("FeatureFlagsSupport"));
	id cfg = MSG(id, id, SEL)(cls(@"FFConfiguration"), sel_getUid("shared"));
	id st = cfg ? MSG(id, id, SEL, id, id)(cfg, sel_getUid("stateForFeature:domain:"), str(a, 0), str(a, 1)) : nil;
	r->value = st && [st respondsToSelector:sel_getUid("value")] && MSG(long, id, SEL)(st, sel_getUid("value")) == 1;
}

// ---- set_dynamic_island_suppressed (1050): i -> o nil. SpringBoard's SBSuppressDynamicIslandCompletely default

ROUTINE(set_dynamic_island_suppressed) {
	NSUserDefaults* d = [[NSUserDefaults alloc] initWithSuiteName:@"com.apple.springboard"];
	[d setBool:a->i[0] != 0 forKey:@"SBSuppressDynamicIslandCompletely"];
	[d synchronize];
	usleep(100000);
}
