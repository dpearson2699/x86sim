// x86Sim: the stand-in's app routines (included by simbridge.m): install / uninstall (InstallCoordination), launch /
// open_url / terminate (FrontBoard, RunningBoard), list_apps / app_info (LaunchServices' LSApplicationRecord), push
// (UserNotifications), app_icon (IconServices), install_app_data_container, send_signal. What each answers, and the
// in-phone calls Apple's Bridge makes for it: docs/protocols/BRIDGE.md. Parts that are x86Sim's own (not the Bridge's)
// say so: they come from host/openurl's own in-device code, which ran simctl's app commands before PR #116.

// ---- RunningBoard / FrontBoard helpers

// the app's pid as RunningBoard has it, -1 when it is not running
static int runningPid(NSString* bid) {
	id pred = MSG(id, id, SEL, id)(cls(@"RBSProcessPredicate"), sel_getUid("predicateMatchingBundleIdentifier:"), bid);
	NSError* err = nil;
	id h = pred ? MSG(id, id, SEL, id, NSError* __autoreleasing*)(cls(@"RBSProcessHandle"), sel_getUid("handleForPredicate:error:"), pred, &err) : nil;
	if (!h) return -1;
	return [h respondsToSelector:sel_getUid("pid")] ? MSG(int, id, SEL)(h, sel_getUid("pid")) : 0;
}
static BOOL running(NSString* bid) { return runningPid(bid) >= 0; }

// One replacement at a time per app, and no launch of it from this Bridge meanwhile (launch_app waits for it)
static NSLock* appLock(NSString* bid) {
	static NSMutableDictionary* locks;
	static dispatch_once_t once;
	dispatch_once(&once, ^{ locks = [NSMutableDictionary dictionary]; });
	@synchronized (locks) {
		if (!locks[bid]) locks[bid] = [NSLock new];
		return locks[bid];
	}
}

// A LaunchServices record's property, asked directly (an unknown selector's exception: nil / NO)
static id prop(id rec, const char* sel) {
	if (!rec) return nil;
	@try { return MSG(id, id, SEL)(rec, sel_getUid(sel)); } @catch (id e) { return nil; }
}
static BOOL flag(id rec, const char* sel) {
	if (!rec) return NO;
	@try { return MSG(BOOL, id, SEL)(rec, sel_getUid(sel)); } @catch (id e) { return NO; }
}

// RunningBoard ends the app directly (what FrontBoard's terminate ends in)
static NSError* rbsTerminate(NSString* bid) {
	id pred = MSG(id, id, SEL, id)(cls(@"RBSProcessPredicate"), sel_getUid("predicateMatchingBundleIdentifier:"), bid);
	id ctx = [alloc_(@"RBSTerminateContext") initWithExplanation:@"Termination requested by simulator host"];
	MSG(void, id, SEL, long)(ctx, sel_getUid("setReportType:"), 0);
	MSG(void, id, SEL, long)(ctx, sel_getUid("setMaximumTerminationResistance:"), 40);
	id req = [alloc_(@"RBSTerminateRequest") initWithPredicate:pred context:ctx];
	NSError* err = nil;
	BOOL ok = req && MSG(BOOL, id, SEL, NSError* __autoreleasing*)(req, sel_getUid("execute:"), &err);
	return ok ? nil : err ?: posixError(ESRCH, @"Application termination failed.", @"RBSTerminateRequest failed");
}

// The Bridge's terminate: -[FBSSystemService terminateApplication:forReason:5 andReport:NO withDescription:
// @"Termination requested by simulator host" completion:^(BOOL, NSError*)], waiting for the completion; FrontBoard's
// error as it comes, POSIX 3 when it fails without one, POSIX 51 without the service.
// x86Sim: FrontBoard's completion often comes seconds after the app is gone here (or never: visionOS's SurfBoard), so
// the answer is given once RunningBoard no longer has the process (polled every 20 ms, plus up to 1 s for FrontBoard's
// completion: an open of the same app before it ended its scene started nothing), and RunningBoard ends the app itself
// when FrontBoard has not within 1.5 s. A stopped app answers at once, with the error Apple's Bridge relays from
// FrontBoard for it (POSIX 3, "found nothing to terminate").
static NSError* terminateApp(NSString* bid) {
	if (!running(bid))
		return posixError(ESRCH, [NSString stringWithFormat:@"The request to terminate \"%@\" failed. found nothing to terminate", bid],
			@"found nothing to terminate");
	id svc = MSG(id, id, SEL)(cls(@"FBSSystemService"), sel_getUid("sharedService"));
	if (!svc) return posixError(ENETUNREACH, @"Application termination failed.", @"A connection to the system service could not be established.");
	__block volatile int answered = 0;
	__block BOOL fbsOk = NO;
	__block NSError* fbsErr = nil;
	void (^completion)(BOOL, NSError*) = ^(BOOL ok, NSError* err) {
		fbsOk = ok;
		fbsErr = err;
		answered = 1;
	};
	MSG(void, id, SEL, id, long, BOOL, id, id)(svc, sel_getUid("terminateApplication:forReason:andReport:withDescription:completion:"),
		bid, 5, NO, @"Termination requested by simulator host", completion);
	uint64_t t0 = clock_gettime_nsec_np(CLOCK_MONOTONIC);
	BOOL rbsTried = NO;
	for (;;) {
		usleep(20000);
		uint64_t ms = (clock_gettime_nsec_np(CLOCK_MONOTONIC) - t0) / 1000000;
		if (!running(bid)) {
			uint64_t gone = ms;
			while (!answered && !rbsTried && ms < gone + 1000) {
				usleep(20000);
				ms = (clock_gettime_nsec_np(CLOCK_MONOTONIC) - t0) / 1000000;
			}
			LOG("terminate %s: gone after %llu ms (%s)", bid.UTF8String, (unsigned long long)gone,
				rbsTried ? "RunningBoard" : answered ? "FrontBoard answered" : "FrontBoard, no answer in 1 s");
			return nil;
		}
		if (!rbsTried && ((answered && !fbsOk) || ms >= 1500)) {
			rbsTried = YES;
			NSError* e = rbsTerminate(bid);
			if (e && running(bid)) return fbsErr ?: e;
		}
		if (ms >= 15000) return fbsErr ?: posixError(ETIMEDOUT, @"Application termination failed.", @"still running after 15 s");
	}
}

// FrontBoard's open-application service (SpringBoard's): {pid} or the error, waiting up to `secs`
static NSError* openApp(NSString* bid, NSDictionary* options, int secs, int* pid) {
	*pid = -1;
	id svc = MSG(id, id, SEL)(cls(@"FBSOpenApplicationService"), sel_getUid("serviceWithDefaultShellEndpoint"));
	if (!svc) return posixError(ENETUNREACH, @"Application launch failed.", @"A connection to the system service could not be established.");
	id opts = MSG(id, id, SEL, id)(cls(@"FBSOpenApplicationOptions"), sel_getUid("optionsWithDictionary:"), options);
	if (!opts) return posixError(EINVAL, @"Application launch failed.", @"Failed to create FBSOpenApplicationOptions.");
	dispatch_semaphore_t done = dispatch_semaphore_create(0);
	__block NSError* error = nil;
	__block int p = -1;
	__block BOOL answered = NO;
	void (^completion)(id, NSError*) = ^(id process, NSError* err) {
		error = err;
		if (!err && [process respondsToSelector:sel_getUid("pid")]) p = MSG(int, id, SEL)(process, sel_getUid("pid"));
		answered = YES;
		dispatch_semaphore_signal(done);
	};
	MSG(void, id, SEL, id, id, id)(svc, sel_getUid("openApplication:withOptions:completion:"), bid, opts, completion);
	dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, (int64_t)secs * NSEC_PER_SEC));
	if (!answered) return posixError(ETIMEDOUT, @"Application launch failed.", [NSString stringWithFormat:@"FrontBoard did not answer in %d s", secs]);
	*pid = p;
	return error;
}

static NSString* fbsKey(const char* name, NSString* fallback) { return constant(name, fallback); }

// arm64 under the JIT often needs more than 30 s for a cold app's open (x86Sim: X86SIM_ARCH)
static int openSecs(void) {
	const char* a = getenv("X86SIM_ARCH");
	return a && !strcmp(a, "arm64") ? 120 : 60;
}

// ---- launch_app (1006): s bundle, o options -> o error, i pid

// The Bridge's options -> FrontBoard's: environment, arguments, stdout, stderr, wait_for_debugger in the debug options
// (FBSDebugOptionKey*), enableCheckedAllocations as __EnableMTE there, binpref as FBSDebugOptionKeyPreferredCPU;
// payload_url, activate_suspended, event_type (background_fetch: FBSActivateForEventOptionTypeBackgroundContentFetching,
// anything else EINVAL) at the top, PromptUnlockDevice, revealIcon and SpringBoard's DisableWatchdog always; the app's
// LaunchServices sequence number and cache GUID (FrontBoard retries a launch that races an install with them).
ROUTINE(launch_app) {
	NSString* bid = str(a, 0);
	NSDictionary* o = unarchive(a);
	if (![o isKindOfClass:NSDictionary.class]) o = @{};
	r->i = -1;
	if (!bid.length) {
		ANSWER(obj0, [NSError errorWithDomain:NSPOSIXErrorDomain code:EINVAL
			userInfo:@{ NSLocalizedDescriptionKey: @"Bundle ID not specified in call to launchApplicationWithID:options:error:" }]);
		return;
	}
	LOG("Requesting launch of %s with options: %s", bid.UTF8String, o.description.UTF8String);
	NSMutableDictionary* dbg = [NSMutableDictionary dictionary];
	NSMutableDictionary* d = [NSMutableDictionary dictionary];
	// each option only of the class FrontBoard takes for it (another: left out)
	id v;
	if ((v = ofClass(o[@"environment"], NSDictionary.class))) dbg[fbsKey("FBSDebugOptionKeyEnvironment", @"__Environment")] = v;
	if ((v = ofClass(o[@"arguments"], NSArray.class))) dbg[fbsKey("FBSDebugOptionKeyArguments", @"__Arguments")] = v;
	if ((v = ofClass(o[@"stdout"], NSString.class))) dbg[fbsKey("FBSDebugOptionKeyStandardOutPath", @"__StandardOutPath")] = v;
	if ((v = ofClass(o[@"stderr"], NSString.class))) dbg[fbsKey("FBSDebugOptionKeyStandardErrorPath", @"__StandardErrorPath")] = v;
	if ((v = number(o[@"wait_for_debugger"]))) dbg[fbsKey("FBSDebugOptionKeyWaitForDebugger", @"__WaitForDebugger")] = v;
	if ((v = ofClass(o[@"payload_url"], NSURL.class))) d[fbsKey("FBSOpenApplicationOptionKeyPayloadURL", @"__PayloadURL")] = v;
	if ((v = number(o[@"enableCheckedAllocations"]))) dbg[@"__EnableMTE"] = v;
	NSString* cpuKey = constant("FBSDebugOptionKeyPreferredCPU", nil);
	if (cpuKey && [o[@"binpref"] isKindOfClass:NSNumber.class]) {
		// x86Sim: the CPU type as given (CoreSimulatorUtilities' sim_cpuType maps a name to it on Apple's side)
		id slice = MSG(id, id, SEL, int)(cls(@"FBSProcessExecutableSlice"), sel_getUid("sliceWithType:"), [o[@"binpref"] intValue]);
		if (slice) dbg[cpuKey] = slice;
	}
	if (o[@"event_type"]) {
		if (![o[@"event_type"] isEqual:@"background_fetch"]) {
			ANSWER(obj0, [NSError errorWithDomain:NSPOSIXErrorDomain code:EINVAL userInfo:@{ NSLocalizedDescriptionKey:
				[NSString stringWithFormat:@"Unrecognized SimDeviceLaunchApplicationEventType: %@", o[@"event_type"]] }]);
			return;
		}
		d[fbsKey("FBSOpenApplicationOptionKeyActivateForEvent", @"__ActivateForEvent")] =
			@{ fbsKey("FBSActivateForEventOptionTypeBackgroundContentFetching", @"BackgroundContentFetching"): @{} };
	}
	d[fbsKey("FBSOpenApplicationOptionKeyDebuggingOptions", @"__DebugOptions")] = dbg;
	d[fbsKey("FBSOpenApplicationOptionKeyPromptUnlockDevice", @"__PromptUnlockDevice")] = @YES;
	if ((v = number(o[@"activate_suspended"]))) d[fbsKey("FBSOpenApplicationOptionKeyActivateSuspended", @"__ActivateSuspended")] = v;
	d[@"revealIcon"] = @YES;
	NSString* wd = constant("SBSOpenApplicationOptionKeyDisableWatchdog", nil);
	if (wd) d[wd] = @YES;
	if (truth(o[@"terminate_running_process"]) && running(bid)) {
		NSError* e = terminateApp(bid);
		// nothing to terminate is not a failure
		if (e && !([e.domain isEqual:NSPOSIXErrorDomain] && e.code == ESRCH)) {
			LOG("Unable to terminate running application %s: %s", bid.UTF8String, e.description.UTF8String);
			ANSWER(obj0, posixError(e.code ?: EIO, @"Application termination failed.", e.localizedDescription));
			return;
		}
	}
	// not while install_app_data_container replaces the app's data
	NSLock* busy = appLock(bid);
	[busy lock];
	[busy unlock];
	const BOOL waits = truth(o[@"wait_for_debugger"]);
	NSString* errDomain = constant("FBSOpenApplicationServiceErrorDomain", @"FBSOpenApplicationServiceErrorDomain");
	uint64_t t0 = clock_gettime_nsec_np(CLOCK_MONOTONIC);
	NSError* err = nil;
	for (int attempt = 1;; attempt++) {
		id proxy = MSG(id, id, SEL, id)(cls(@"LSApplicationProxy"), sel_getUid("bundleProxyForIdentifier:"), bid);
		if (proxy) {
			unsigned long seq = MSG(unsigned long, id, SEL)(proxy, sel_getUid("sequenceNumber"));
			NSUUID* guid = MSG(id, id, SEL)(proxy, sel_getUid("cacheGUID"));
			NSString* sk = constant("FBSOpenApplicationOptionKeyLSSequenceNumber", nil), *gk = constant("FBSOpenApplicationOptionKeyLSCacheGUID", nil);
			if (sk) d[sk] = @(seq);
			if (gk && [guid isKindOfClass:NSUUID.class]) d[gk] = guid.UUIDString;
		}
		int pid = -1;
		// with a debugger to wait for, FrontBoard answers once the app runs (after the debugger resumed it): the answer
		// waits for it (the client gives up first: host/openurl/bridge.m)
		err = openApp(bid, d, waits ? 3600 : openSecs(), &pid);
		const uint64_t secs = (clock_gettime_nsec_np(CLOCK_MONOTONIC) - t0) / NSEC_PER_SEC;
		if (!err && pid > 0) {
			LOG("Launch successful for '%s', pid: %d", bid.UTF8String, pid);
			r->i = pid;
			return;
		}
		if (!err) {
			// x86Sim: an open FrontBoard completes with neither a process nor an error started nothing: it came while
			// FrontBoard still ended the app's previous process (a terminate and a launch in a row); again after a pause
			if (attempt > 12) { err = posixError(ETIMEDOUT, @"Application launch failed.", @"FrontBoard started no process"); break; }
			usleep(250000);
			const int p = runningPid(bid);
			if (p >= 0) { r->i = p > 0 ? p : -1; return; }
			LOG("launch %s: opened without a process (attempt %d): again", bid.UTF8String, attempt);
			continue;
		}
		// the Bridge's retries: an app FrontBoard does not know yet (4: just installed) a few times, a LaunchServices
		// sequence number mismatch (9) and errors outside FrontBoard until the retry timeout (120 s)
		const BOOL fbs = [err.domain isEqual:errDomain];
		if (fbs && err.code == 9 && secs < 120) { LOG("LS sequence number mismatch launching '%s': retrying", bid.UTF8String); continue; }
		if (fbs && err.code == 4 && attempt < 4) { LOG("application not found for '%s': retrying", bid.UTF8String); sleep(1); continue; }
		if (!fbs && secs < 120 && !waits && ![err.domain isEqual:NSPOSIXErrorDomain]) { LOG("Non-FBS error launching '%s': %s", bid.UTF8String, err.description.UTF8String); sleep(1); continue; }
		break;
	}
	LOG("Unrecoverable error launching '%s': %s", bid.UTF8String, err.description.UTF8String);
	ANSWER(obj0, err);
}

// ---- terminate_app (1019): s bundle -> o error

ROUTINE(terminate_app) {
	ANSWER(obj0, terminateApp(str(a, 0)));
}

// ---- open_url (1001): s url -> o error

// The Bridge asks LaunchServices (-[LSApplicationWorkspace openURL:withOptions:error:]); x86Sim opens the app that
// claims the URL through FrontBoard with the URL as its payload (what lsd does once it picked the app): lsd aborted on
// an open from a launchd job here (host/openurl/openurl.m). No app for it: LaunchServices' error, as the Bridge
// answers it (LSApplicationWorkspaceErrorDomain 115, observed).
ROUTINE(open_url) {
	NSString* u = str(a, 0);
	NSURL* url = [NSURL URLWithString:u];
	if (!url) { ANSWER(obj0, [NSError errorWithDomain:NSPOSIXErrorDomain code:EINVAL userInfo:nil]); return; }
	id w = MSG(id, id, SEL)(cls(@"LSApplicationWorkspace"), sel_getUid("defaultWorkspace"));
	NSString* bid = nil;
	if ([w respondsToSelector:sel_getUid("applicationForOpeningResource:")]) {
		id app = MSG(id, id, SEL, id)(w, sel_getUid("applicationForOpeningResource:"), url);
		if ([app respondsToSelector:sel_getUid("applicationIdentifier")]) bid = MSG(id, id, SEL)(app, sel_getUid("applicationIdentifier"));
	}
	if (!bid.length)
		for (id proxy in MSG(id, id, SEL, id)(w, sel_getUid("applicationsAvailableForHandlingURLScheme:"), url.scheme)) {
			bid = MSG(id, id, SEL)(proxy, sel_getUid("bundleIdentifier"));
			if (bid.length) break;
		}
	if (!bid.length && [url.scheme hasPrefix:@"http"]) bid = @"com.apple.mobilesafari";
	LOG("Opening URL (%s) with %s", u.UTF8String, bid.UTF8String ?: "nothing");
	if (!bid.length) {
		ANSWER(obj0, [NSError errorWithDomain:@"LSApplicationWorkspaceErrorDomain" code:115 userInfo:nil]);
		return;
	}
	int pid;
	NSError* e = openApp(bid, @{ fbsKey("FBSOpenApplicationOptionKeyPromptUnlockDevice", @"__PromptUnlockDevice"): @YES,
		fbsKey("FBSOpenApplicationOptionKeyActivateSuspended", @"__ActivateSuspended"): @NO,
		fbsKey("FBSOpenApplicationOptionKeyPayloadURL", @"__PayloadURL"): url }, openSecs(), &pid);
	if (e) LOG("Failed to open URL (%s) with %s: %s", u.UTF8String, bid.UTF8String, e.description.UTF8String);
	ANSWER(obj0, e);
}

// ---- install_app (1003) / install_app_with_info (1004): s path, o options -> (o info,) o error

// +[IXAppInstallCoordinator installApplication:consumeSource:NO options:completion:] with MIInstallOptions
// (installTargetType 1, developerInstall, userInitiated, skipWatchAppInstall from the options' SkipWatchAppInstall),
// retried while installd can't yet read the bundle ("Could not access item to be installed at")
static NSError* install(hs_args* a, NSDictionary** info) {
	framework(PF("InstallCoordination"));
	framework(PF("MobileInstallation"));
	NSString* path = str(a, 0);
	NSDictionary* o = unarchive(a);
	NSURL* url = [path hasPrefix:@"/"] ? [NSURL fileURLWithPath:path] : [NSURL URLWithString:path];
	LOG("Request received for installation of %s with options: %s", path.UTF8String, [o description].UTF8String ?: "{}");
	if (!url)
		return [NSError errorWithDomain:NSPOSIXErrorDomain code:EINVAL userInfo:@{ NSLocalizedDescriptionKey: @"Failed to install the requested application",
			NSLocalizedFailureReasonErrorKey: @"A valid path was not provided.",
			NSLocalizedRecoverySuggestionErrorKey: @"Provide a valid path to the desired application bundle.", @"bundleURL": path }];
	id opts = [cls(@"MIInstallOptions") new];
	MSG(void, id, SEL, unsigned long)(opts, sel_getUid("setInstallTargetType:"), 1);
	MSG(void, id, SEL, BOOL)(opts, sel_getUid("setDeveloperInstall:"), YES);
	if ([opts respondsToSelector:sel_getUid("setUserInitiated:")]) MSG(void, id, SEL, BOOL)(opts, sel_getUid("setUserInitiated:"), YES);
	if ([o isKindOfClass:NSDictionary.class] && number(o[@"SkipWatchAppInstall"]) &&
		[opts respondsToSelector:sel_getUid("setSkipWatchAppInstall:")])
		MSG(void, id, SEL, BOOL)(opts, sel_getUid("setSkipWatchAppInstall:"), [o[@"SkipWatchAppInstall"] boolValue]);
	// Info.plist read each time (NSBundle keeps a bundle's for the life of the process: a reinstall from the same path
	// with another bundle id reported the old one)
	NSString* bid = ofClass([NSDictionary dictionaryWithContentsOfURL:[url URLByAppendingPathComponent:@"Info.plist"]][(__bridge NSString*)kCFBundleIdentifierKey], NSString.class);
	NSError* err = nil;
	for (int attempt = 0;; attempt++) {
		dispatch_semaphore_t done = dispatch_semaphore_create(0);
		__block NSError* e = nil;
		void (^completion)(id, NSError*) = ^(id rec, NSError* error) {
			(void)rec;
			e = error;
			dispatch_semaphore_signal(done);
		};
		MSG(void, id, SEL, id, BOOL, id, id)(cls(@"IXAppInstallCoordinator"), sel_getUid("installApplication:consumeSource:options:completion:"),
			url, NO, opts, completion);
		if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 600 * NSEC_PER_SEC)))
			e = posixError(ETIMEDOUT, @"Failed to install the requested application", @"InstallCoordination did not answer in 600 s");
		err = e;
		if (!err || attempt >= 5 || ![err.localizedFailureReason containsString:@"Could not access item to be installed at"]) break;
		LOG("App installation failed, retrying.  Reason: %s", err.localizedFailureReason.UTF8String);
		sleep(1);
	}
	if (!err && info) {
		NSMutableDictionary* d = [NSMutableDictionary dictionary];
		if (bid) {
			d[@"bundleID"] = bid;
			NSError* le = nil;
			id rec = [alloc_(@"LSApplicationRecord") initWithBundleIdentifier:bid allowPlaceholder:NO error:&le];
			id u = prop(rec, "URL");
			if (u) d[@"installURL"] = u;
			id pi = prop(rec, "persistentIdentifier");
			if (pi) d[@"persistentIdentifier"] = pi;
		}
		*info = d;
	}
	LOG("install %s (%s): %s", path.UTF8String, bid.UTF8String ?: "?", err ? err.description.UTF8String : "ok");
	return err;
}

ROUTINE(install_app) {
	ANSWER(obj0, install(a, NULL));
}

ROUTINE(install_app_with_info) {
	NSDictionary* info = nil;
	NSError* e = install(a, &info);
	ANSWER(obj0, info);
	ANSWER(obj1, e);
}

// ---- uninstall_app (1005): s bundle, o options -> o error

// what InstallCoordination answers Apple's Bridge for an app that can't be removed
static NSError* undeletable(NSString* bid) {
	return posixError(EPERM, @"Failed to uninstall the requested application", [NSString stringWithFormat:@"%@ can't be removed", bid]);
}

// +[IXAppInstallCoordinator uninstallAppWithBundleID:requestUserConfirmation:NO completion:^(NSError*)], waited for,
// with the Bridge's entitlements (InstallCoordination refuses what they don't allow). An app LaunchServices says can't
// be deleted (the system's) is refused here first, as InstallCoordination refuses it for Apple's Bridge.
ROUTINE(uninstall_app) {
	framework(PF("InstallCoordination"));
	NSString* bid = str(a, 0);
	LOG("Request received for uninstallation of %s", bid.UTF8String);
	NSError* le = nil;
	id rec = bid.length ? [alloc_(@"LSApplicationRecord") initWithBundleIdentifier:bid allowPlaceholder:NO error:&le] : nil;
	if (rec && !flag(rec, "isDeletable")) {
		ANSWER(obj0, undeletable(bid));
		return;
	}
	dispatch_semaphore_t done = dispatch_semaphore_create(0);
	__block NSError* err = nil;
	void (^completion)(NSError*) = ^(NSError* e) {
		err = e;
		dispatch_semaphore_signal(done);
	};
	MSG(void, id, SEL, id, BOOL, id)(cls(@"IXAppInstallCoordinator"), sel_getUid("uninstallAppWithBundleID:requestUserConfirmation:completion:"),
		bid, NO, completion);
	if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 600 * NSEC_PER_SEC)))
		err = posixError(ETIMEDOUT, @"Failed to uninstall the requested application", @"InstallCoordination did not answer in 600 s");
	ANSWER(obj0, err);
}

// ---- list_apps (1011) / app_info (1012)

// What the Bridge's own LSApplicationRecord category answers (verified: it adds these to the record):
// applicationType from typeForInstallMachinery (User and Internal as they are, nil: User, anything else: System);
// internal: that type is Internal or the app tags have SBInternalAppTag; hidden: the tags have "hidden"; a system app:
// developerType 1 or team identifier 0000000000; removable: isDeletable; a developer app: the category's isRemovable,
// so isDeletable too (observed: true for installed apps, false for the system's)
static NSString* appType(id rec) {
	NSString* t = prop(rec, "typeForInstallMachinery");
	NSString* user = constant("LSUserApplicationType", @"User"), *internal = constant("LSInternalApplicationType", @"Internal");
	if (!t || [t isEqual:user]) return user;
	if ([t isEqual:internal]) return internal;
	return constant("LSSystemApplicationType", @"System");
}
static BOOL tagged(id rec, NSString* tag) {
	NSArray* tags = prop(rec, "appTags");
	return [tags isKindOfClass:NSArray.class] && [tags containsObject:tag];
}
static BOOL appInternal(id rec) { return [appType(rec) isEqual:constant("LSInternalApplicationType", @"Internal")] || tagged(rec, @"SBInternalAppTag"); }
static BOOL appHidden(id rec) { return tagged(rec, @"hidden"); }
static BOOL appSystem(id rec) {
	@try { if (MSG(unsigned, id, SEL)(rec, sel_getUid("developerType")) == 1) return YES; } @catch (id e) {}
	return [prop(rec, "teamIdentifier") isEqual:@"0000000000"];
}

// An LSApplicationRecord as the Bridge describes it: CFBundleIdentifier, CFBundleExecutable (the executable's name),
// CFBundleName (localizedShortName), CFBundleShortVersionString, CFBundleVersion (exactBundleVersion),
// CFBundleDisplayName (localizedName), ApplicationType, SBAppTags, Path (the bundle's path), Bundle (its URL),
// GroupContainers ({id: URL}), DataContainer / BundleContainer (URLs), IsRemovable, IsAppClip (0/1), IsFirstParty
// (isSystemApp), IsHidden, IsDeveloperApp, LSApplicationLaunchProhibited (only when it is). (The Bridge's code also
// asks isInternal, but its answers on iOS 27.2 have no IsInternal: observed, and left out here too.)
static NSDictionary* appProperties(id rec) {
	NSMutableDictionary* p = [NSMutableDictionary dictionary];
	id v;
	if ((v = prop(rec, "bundleIdentifier"))) p[(__bridge NSString*)kCFBundleIdentifierKey] = v;
	if ((v = [prop(rec, "executableURL") lastPathComponent])) p[(__bridge NSString*)kCFBundleExecutableKey] = v;
	if ((v = prop(rec, "localizedShortName"))) p[(__bridge NSString*)kCFBundleNameKey] = v;
	if ((v = prop(rec, "shortVersionString"))) p[@"CFBundleShortVersionString"] = v;
	if ((v = prop(rec, "exactBundleVersion"))) p[(__bridge NSString*)kCFBundleVersionKey] = v;
	if ((v = prop(rec, "localizedName"))) p[@"CFBundleDisplayName"] = v;
	p[@"ApplicationType"] = appType(rec);
	if ((v = prop(rec, "appTags"))) p[@"SBAppTags"] = v;
	if ((v = [prop(rec, "URL") path])) p[@"Path"] = v;
	if ((v = prop(rec, "URL"))) p[@"Bundle"] = v;
	if ((v = prop(rec, "groupContainerURLs"))) p[@"GroupContainers"] = v;
	if ((v = prop(rec, "dataContainerURL"))) p[@"DataContainer"] = v;
	if ((v = prop(rec, "bundleContainerURL"))) p[@"BundleContainer"] = v;
	p[@"IsRemovable"] = @(flag(rec, "isDeletable"));
	p[@"IsAppClip"] = @(prop(rec, "appClipMetadata") != nil ? 1 : 0);
	p[@"IsFirstParty"] = @(appSystem(rec));
	p[@"IsHidden"] = @(appHidden(rec));
	p[@"IsDeveloperApp"] = @(flag(rec, "isDeletable"));
	if (flag(rec, "isLaunchProhibited")) p[@"LSApplicationLaunchProhibited"] = @YES;
	return p;
}

// list_apps: -> o {bundle id: properties}, o error (nil). +[LSApplicationRecord enumeratorWithOptions:0x10] without the
// hidden, internal and launch-prohibited apps
ROUTINE(list_apps) {
	NSMutableDictionary* all = [NSMutableDictionary dictionary];
	id en = MSG(id, id, SEL, unsigned long)(cls(@"LSApplicationRecord"), sel_getUid("enumeratorWithOptions:"), 0x10);
	if ([en respondsToSelector:sel_getUid("setFilter:")]) {
		BOOL (^filter)(id) = ^BOOL(id rec) { return !appHidden(rec) && !appInternal(rec) && !flag(rec, "isLaunchProhibited"); };
		MSG(void, id, SEL, id)(en, sel_getUid("setFilter:"), filter);
	}
	for (id rec in en) {
		@autoreleasepool {
			NSString* bid = prop(rec, "bundleIdentifier");
			if (bid) all[bid] = appProperties(rec);
		}
	}
	ANSWER(obj0, all);
}

// app_info: s bundle -> o properties, o error. Empty: POSIX 22 ("Invalid bundle identifier", bundleIdentifierLength);
// no record: POSIX 3 ("Application not found", bundleIdentifier, LaunchServices' error as lsErrorDomain /
// lsErrorCode / lsErrorDescription)
ROUTINE(app_info) {
	NSString* bid = str(a, 0);
	if (!bid.length) {
		ANSWER(obj1, [NSError errorWithDomain:NSPOSIXErrorDomain code:EINVAL userInfo:@{ NSLocalizedDescriptionKey: @"Invalid bundle identifier",
			NSLocalizedFailureReasonErrorKey: @"Bundle identifier was empty or was not valid UTF-8",
			@"bundleIdentifierLength": @(strnlen(a->s[0], HS_STR)) }]);
		return;
	}
	NSError* le = nil;
	id rec = [alloc_(@"LSApplicationRecord") initWithBundleIdentifier:bid allowPlaceholder:NO error:&le];
	if (!rec) {
		NSMutableDictionary* u = [@{ NSLocalizedDescriptionKey: @"Application not found",
			NSLocalizedFailureReasonErrorKey: @"No application record found for that bundle identifier", @"bundleIdentifier": bid } mutableCopy];
		if (le) {
			u[@"lsErrorDomain"] = le.domain;
			u[@"lsErrorCode"] = @(le.code);
			u[@"lsErrorDescription"] = le.userInfo[NSDebugDescriptionErrorKey] ?: le.localizedDescription;
		}
		ANSWER(obj1, [NSError errorWithDomain:NSPOSIXErrorDomain code:ESRCH userInfo:u]);
		return;
	}
	ANSWER(obj0, appProperties(rec));
}

// ---- send_push_notification (1027): o {BundleID, Payload} -> o error

// +[UNNotificationRequest requestWithIdentifier:pushPayload:bundleIdentifier:] added through a UNUserNotificationCenter
// for the app (entitlement com.apple.private.usernotifications.notification-simulator). A content-available payload's
// background launch is the caller's (CoreSimulator's SimDevice: host/openurl/bridge.m bridgePush), not the Bridge's.
ROUTINE(send_push_notification) {
	framework(FW("UserNotifications"));
	NSDictionary* o = unarchive(a);
	NSString* bid = [o isKindOfClass:NSDictionary.class] ? o[@"BundleID"] : nil;
	NSDictionary* payload = [o isKindOfClass:NSDictionary.class] ? o[@"Payload"] : nil;
	if (![bid isKindOfClass:NSString.class] || !bid.length || ![payload isKindOfClass:NSDictionary.class]) {
		ANSWER(obj0, [NSError errorWithDomain:NSPOSIXErrorDomain code:EINVAL userInfo:@{ NSLocalizedDescriptionKey: @"Missing bundle identifier or payload" }]);
		return;
	}
	if (!payload[@"aps"]) {
		ANSWER(obj0, [NSError errorWithDomain:NSPOSIXErrorDomain code:EINVAL userInfo:@{ NSLocalizedDescriptionKey: @"Notification payload is missing the aps key" }]);
		return;
	}
	id req = MSG(id, id, SEL, id, id, id)(cls(@"UNNotificationRequest"), sel_getUid("requestWithIdentifier:pushPayload:bundleIdentifier:"),
		NSUUID.UUID.UUIDString, payload, bid);
	if (!req) {
		ANSWER(obj0, [NSError errorWithDomain:NSPOSIXErrorDomain code:ENOMEM userInfo:@{ NSLocalizedDescriptionKey: @"Failed to allocate UNNotificationRequest" }]);
		return;
	}
	id center = [alloc_(@"UNUserNotificationCenter") initWithBundleIdentifier:bid];
	dispatch_semaphore_t done = dispatch_semaphore_create(0);
	__block NSError* err = nil;
	void (^completion)(NSError*) = ^(NSError* e) {
		err = e;
		dispatch_semaphore_signal(done);
	};
	MSG(void, id, SEL, id, id)(center, sel_getUid("addNotificationRequest:withCompletionHandler:"), req, completion);
	if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 30 * NSEC_PER_SEC)))
		err = posixError(ETIMEDOUT, @"Failed to send the notification", @"UserNotifications did not answer in 30 s");
	ANSWER(obj0, err);
}

// ---- send_signal (1048): i pid, i signal -> o error

ROUTINE(send_signal) {
	const int pid = a->i[0], sig = a->i[1];
	NSError* e = nil;
	if (sig < 0 || sig >= NSIG)
		e = posixError(EINVAL, @"Invalid signal number", [NSString stringWithFormat:@"Signal must be between 0 and %d", NSIG - 1]);
	else if (pid <= 0)
		e = posixError(EINVAL, @"Invalid process ID", @"Process ID must be greater than 0");
	else if (kill(pid, sig) != 0) {
		const int n = errno;
		if (n == ESRCH) e = posixError(n, @"Process not found", [NSString stringWithFormat:@"No process with PID %d exists", pid]);
		else if (n == EINVAL) e = posixError(n, @"Invalid signal", [NSString stringWithFormat:@"Signal %d is invalid", sig]);
		else if (n == EPERM) e = posixError(n, @"Permission denied", [NSString stringWithFormat:@"Insufficient permissions to send signal to process %d", pid]);
		else e = posixError(n, @"Failed to send signal", [NSString stringWithFormat:@"kill() returned error: %s", strerror(n)]);
	}
	ANSWER(obj0, e);
}

// ---- app_icon (1049): s bundle id or path, o {preferredWidth, preferredHeight, preferredScale} -> o PNG data, o error

// IconServices: an ISIcon for the bundle (or the app at the path), its image for an ISImageDescriptor of that size and
// scale (prepared when it is still the placeholder), as PNG (ImageIO)
ROUTINE(app_icon) {
	framework(PF("IconServices"));
	framework(FW("ImageIO"));
	framework(FW("UniformTypeIdentifiers"));
	NSString* who = str(a, 0);
	NSDictionary* o = unarchive(a);
	if (!who.length || !o) {
		ANSWER(obj1, posixError(EINVAL, @"Invalid parameters", @"Bundle identifier and parameters are required"));
		return;
	}
	if (![o isKindOfClass:NSDictionary.class]) {
		ANSWER(obj1, posixError(EINVAL, @"Invalid parameters format", @"Parameters must be a dictionary"));
		return;
	}
	if (!number(o[@"preferredWidth"]) || !number(o[@"preferredHeight"]) || !number(o[@"preferredScale"])) {
		ANSWER(obj1, posixError(EINVAL, @"Missing required parameters",
			@"bundleIdentifierOrPath, preferredWidth, preferredHeight, and preferredScale are required"));
		return;
	}
	const double w = [o[@"preferredWidth"] doubleValue], h = [o[@"preferredHeight"] doubleValue], scale = [o[@"preferredScale"] doubleValue];
	id icon = nil;
	if ([who containsString:@"/"]) {
		icon = [alloc_(@"ISIcon") initWithURL:[NSURL fileURLWithPath:who]];
	} else {
		NSError* le = nil;
		id rec = [alloc_(@"LSApplicationRecord") initWithBundleIdentifier:who allowPlaceholder:YES error:&le];
		if (!rec) {
			ANSWER(obj1, posixError(EINVAL, @"Invalid parameters", @"The provided bundle identifier did not correspond to an application bundle."));
			return;
		}
		icon = [alloc_(@"ISIcon") initWithBundleIdentifier:who];
	}
	id desc = [alloc_(@"ISImageDescriptor") initWithSize:(size2){ w, h } scale:scale];
	id image = icon && desc ? MSG(id, id, SEL, id)(icon, sel_getUid("imageForDescriptor:"), desc) : nil;
	if (image && [image respondsToSelector:sel_getUid("placeholder")] && MSG(BOOL, id, SEL)(image, sel_getUid("placeholder")))
		image = MSG(id, id, SEL, id)(icon, sel_getUid("prepareImageForDescriptor:"), desc);
	void* cg = image ? MSG(void*, id, SEL)(image, sel_getUid("CGImage")) : NULL;
	if (!cg) {
		ANSWER(obj1, posixError(ENOENT, @"Image retrieval failed", @"Failed to find an icon for the provided app."));
		return;
	}
	void* (*create)(CFMutableDataRef, CFStringRef, size_t, CFDictionaryRef) = dlsym(RTLD_DEFAULT, "CGImageDestinationCreateWithData");
	void (*add)(void*, void*, CFDictionaryRef) = dlsym(RTLD_DEFAULT, "CGImageDestinationAddImage");
	bool (*finalize)(void*) = dlsym(RTLD_DEFAULT, "CGImageDestinationFinalize");
	id type = MSG(id, id, SEL, id)(cls(@"UTType"), sel_getUid("typeWithFilenameExtension:"), @"png");
	NSString* uti = type ? MSG(id, id, SEL)(type, sel_getUid("identifier")) : @"public.png";
	NSMutableData* png = [NSMutableData data];
	void* dst = create ? create((__bridge CFMutableDataRef)png, (__bridge CFStringRef)uti, 1, NULL) : NULL;
	BOOL ok = NO;
	if (dst) {
		add(dst, cg, NULL);
		ok = finalize(dst);
		CFRelease(dst);
	}
	if (!ok || !png.length) {
		ANSWER(obj1, posixError(EIO, @"Render app icon failed", @"Failed to render the app icon data for the provided app."));
		return;
	}
	ANSWER(obj0, png);
}

// ---- install_app_data_container (1032): s path of an .xcappdata -> o error

static NSError* dataError(long code, NSString* desc, NSString* reason, NSString* suggestion, NSError* under) {
	NSMutableDictionary* u = [NSMutableDictionary dictionary];
	u[NSLocalizedDescriptionKey] = desc;
	if (reason) u[NSLocalizedFailureReasonErrorKey] = reason;
	if (suggestion) u[NSLocalizedRecoverySuggestionErrorKey] = suggestion;
	if (under) u[NSUnderlyingErrorKey] = under;
	return [NSError errorWithDomain:NSPOSIXErrorDomain code:code userInfo:u];
}

// The package's AppData replaces the app's data container (AppDataInfo.plist names the app), under a RunningBoard
// termination assertion on the app as the Bridge holds one (it ends the app and keeps it from starting until
// released). The Bridge stages a new container through containermanagerd and swaps it in (container_replace); here the
// package is copied into a staging directory beside the container (with containermanagerd's metadata file from the
// old one), then swapped in with two renames: a failure before the swap leaves the old container as it was.
static NSError* replaceDataContainer(NSURL* data, NSURL* container) {
	NSFileManager* fm = NSFileManager.defaultManager;
	NSURL* parent = container.URLByDeletingLastPathComponent;
	NSString* tag = NSUUID.UUID.UUIDString;
	NSURL* staging = [parent URLByAppendingPathComponent:[@".x86sim-staging-" stringByAppendingString:tag]];
	NSURL* old = [parent URLByAppendingPathComponent:[@".x86sim-old-" stringByAppendingString:tag]];
	NSError* e = nil;
	NSArray* items = [fm contentsOfDirectoryAtURL:data includingPropertiesForKeys:nil options:0 error:&e];
	if (!items) return dataError(EIO, @"Failed to install the requested app data package",
		[NSString stringWithFormat:@"Error reading contents of xcappdata package at path %@", data.path], nil, e);
	if (![fm createDirectoryAtURL:staging withIntermediateDirectories:NO attributes:nil error:&e])
		return dataError(EIO, @"Failed to install the requested application data container", @"Could not create a new data container for the app to stage its contents.", nil, e);
	NSError* fail = nil;
	for (NSURL* item in items) {
		if (![fm copyItemAtURL:item toURL:[staging URLByAppendingPathComponent:item.lastPathComponent] error:&e]) {
			LOG("Error copying item from xcappdata package at path (%s): %s", item.path.UTF8String, e.description.UTF8String);
			fail = dataError(EIO, @"Failed to install the requested app data package", @"Error copying an item from the xcappdata package", nil, e);
			break;
		}
	}
	// containermanagerd's own files in the container (its metadata), which the package does not have
	NSArray* mine = fail ? nil : [fm contentsOfDirectoryAtURL:container includingPropertiesForKeys:nil options:0 error:&e];
	if (!fail && !mine) fail = dataError(EIO, @"Failed to install the requested application data container", @"Could not get the existing data container location for the app.", nil, e);
	for (NSURL* item in mine) {
		if (fail || ![item.lastPathComponent hasPrefix:@".com.apple.mobile_container_manager"]) continue;
		NSURL* to = [staging URLByAppendingPathComponent:item.lastPathComponent];
		[fm removeItemAtURL:to error:nil];
		if (![fm copyItemAtURL:item toURL:to error:&e]) fail = dataError(EIO, @"Failed to install the requested application data container", @"Could not copy the container's metadata.", nil, e);
	}
	if (fail) {
		[fm removeItemAtURL:staging error:nil];
		return fail;
	}
	if (rename(container.fileSystemRepresentation, old.fileSystemRepresentation) != 0) {
		const int n = errno;
		[fm removeItemAtURL:staging error:nil];
		return dataError(n, @"Failed to install the requested application data container", @"Could not promote staged container.", nil, nil);
	}
	if (rename(staging.fileSystemRepresentation, container.fileSystemRepresentation) != 0) {
		const int n = errno;
		rename(old.fileSystemRepresentation, container.fileSystemRepresentation);
		[fm removeItemAtURL:staging error:nil];
		return dataError(n, @"Failed to install the requested application data container", @"Could not promote staged container.", nil, nil);
	}
	[fm removeItemAtURL:old error:nil];
	return nil;
}

// RunningBoard's termination assertion on the app (Bridge: acquireRunningBoardTerminationAssertion): nil when it can't
static id terminationAssertion(NSString* bid, NSError** err) {
	id ident = MSG(id, id, SEL, id)(cls(@"RBSProcessIdentity"), sel_getUid("identityForEmbeddedApplicationIdentifier:"), bid);
	id target = ident ? MSG(id, id, SEL, id)(cls(@"RBSTarget"), sel_getUid("targetWithProcessIdentity:"), ident) : nil;
	id ctx = [alloc_(@"RBSTerminateContext") initWithExplanation:@"App data container install requested"];
	if (ctx) MSG(void, id, SEL, long)(ctx, sel_getUid("setMaximumTerminationResistance:"), 40);
	id as = target && ctx ? [alloc_(@"RBSTerminationAssertion") initWithTarget:target context:ctx] : nil;
	if (!as) {
		*err = posixError(ENOMEM, @"Failed to create termination assertion.", nil);
		return nil;
	}
	NSError* e = nil;
	if (!MSG(BOOL, id, SEL, NSError* __autoreleasing*)(as, sel_getUid("acquireWithError:"), &e)) {
		LOG("Error aquiring termination assertion for %s: %s", bid.UTF8String, e.description.UTF8String);
		*err = e;
		return nil;
	}
	return as;
}

ROUTINE(install_app_data_container) {
	NSString* path = str(a, 0);
	NSFileManager* fm = NSFileManager.defaultManager;
	LOG("Request received to install app data package %s", path.UTF8String);
	NSURL* pkg = [path hasPrefix:@"/"] ? [NSURL fileURLWithPath:path] : [NSURL URLWithString:path];
	if (!pkg) {
		ANSWER(obj0, dataError(EINVAL, @"Failed to install the requested app data package", @"A valid path was not provided.",
			@"Provide a valid path to the desired app data package.", nil));
		return;
	}
	NSURL* infoURL = [pkg URLByAppendingPathComponent:@"AppDataInfo.plist"], *data = [pkg URLByAppendingPathComponent:@"AppData"];
	BOOL isDir = NO;
	const BOOL hasInfo = [fm fileExistsAtPath:infoURL.path], hasData = [fm fileExistsAtPath:data.path isDirectory:&isDir];
	if (!hasInfo || !hasData || !isDir) {
		ANSWER(obj0, dataError(EINVAL, @"Failed to install the requested app data package",
			[NSString stringWithFormat:@"The data package was not valid. (AppDataInfo.plist exists = %@, AppData exists = %@, AppData is directory = %@)",
				hasInfo ? @"YES" : @"NO", hasData ? @"YES" : @"NO", isDir ? @"YES" : @"NO"],
			@"Provide a path to a valid app data package.", nil));
		return;
	}
	NSString* bid = ofClass([NSDictionary dictionaryWithContentsOfURL:infoURL][(__bridge NSString*)kCFBundleIdentifierKey], NSString.class);
	id proxy = bid ? MSG(id, id, SEL, id)(cls(@"LSApplicationProxy"), sel_getUid("applicationProxyForIdentifier:"), bid) : nil;
	NSURL* container = proxy && flag(proxy, "isInstalled") ? ofClass(prop(proxy, "dataContainerURL"), NSURL.class) : nil;
	if (!container) {
		ANSWER(obj0, dataError(ENOENT, @"Failed to install the requested application data container",
			@"The app data package corresponds to an app that isn't currently installed.", @"Provide install the app first, then try again.", nil));
		return;
	}
	NSLock* lock = appLock(bid);
	[lock lock];
	id assertion = nil;
	@try {
		NSError* e = nil;
		assertion = terminationAssertion(bid, &e);
		if (!assertion) {
			ANSWER(obj0, dataError(EBUSY, @"Failed to terminate the specified application", @"Could not acquire termination assertion for application", nil, e));
			return;
		}
		LOG("App data container install requested: %s", bid.UTF8String);
		ANSWER(obj0, replaceDataContainer(data, container));
	} @finally {
		if (assertion) MSG(void, id, SEL)(assertion, sel_getUid("invalidate"));
		[lock unlock];
	}
}
