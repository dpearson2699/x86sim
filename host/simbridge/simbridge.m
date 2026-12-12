// x86Sim: a stand-in for Apple's CoreSimulatorBridge (docs/protocols/BRIDGE.md). It runs in the phone as the launchd
// job com.apple.CoreSimulator.bridge (core mksimdevice.rs, X86SIM_BRIDGE=standin) and answers the same host_support
// MIG interface (subsystem 1000, 51 routines, hswire.h), so the clients (host/openurl/bridge.m, host/pairsimhost)
// work unchanged with either Bridge. Written from the interface and the Bridge's observable behaviour, not from its
// code: each routine calls the in-phone services Apple's does (FrontBoard, InstallCoordination, LaunchServices,
// UserNotifications, CoreLocation's simulation SPI, libAccessibility, UIKitServices, TCC, Security, ...) and answers
// with the same objects and NSErrors (domains, codes, descriptions), or with Apple's own error where a routine can't
// be done here. Only host_support is served: the Bridge's other services (accessibility, SimPasteboardInterface,
// darwin_notification_bridge, lifecycle_support) have no client in x86Sim.
//
// Apple's Bridge receives on a dispatch mach source and runs one request at a time (dispatch_mig_server), so a
// request that blocks (a launch waiting for a debugger, a FrontBoard terminate that never completes) holds every
// later one. Here a thread receives and each request runs on a concurrent queue, its reply sent when it is done.
#import <Foundation/Foundation.h>
#include <objc/message.h>
#include <objc/runtime.h>
#include <mach/mach.h>
#include <dlfcn.h>
#include <math.h>
#include <pthread.h>
#include <notify.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include "hswire.h"

#define MSG(ret, ...) ((ret(*)(__VA_ARGS__))objc_msgSend)

extern kern_return_t bootstrap_check_in(mach_port_t, const char*, mach_port_t*);
// marked unavailable in the tvOS / watchOS SDKs' headers; libSystem has them
extern mach_msg_return_t sb_mach_msg(mach_msg_header_t*, mach_msg_option_t, mach_msg_size_t, mach_msg_size_t, mach_port_name_t,
	mach_msg_timeout_t, mach_port_name_t) __asm__("_mach_msg");
extern void sb_mach_msg_destroy(mach_msg_header_t*) __asm__("_mach_msg_destroy");

static void logf_(const char* fmt, ...) __attribute__((format(printf, 1, 2)));
static void logf_(const char* fmt, ...) {
	char t[32];
	time_t now = time(NULL);
	strftime(t, sizeof t, "%H:%M:%S", localtime(&now));
	va_list ap;
	va_start(ap, fmt);
	fprintf(stderr, "%s simbridge: ", t);
	vfprintf(stderr, fmt, ap);
	fputc('\n', stderr);
	va_end(ap);
}
#define LOG(...) logf_(__VA_ARGS__)

static id cls(NSString* name) { return NSClassFromString(name); }
static void* framework(const char* path) { return dlopen(path, RTLD_NOW | RTLD_GLOBAL); }
#define PF(n) "/System/Library/PrivateFrameworks/" n ".framework/" n
#define FW(n) "/System/Library/Frameworks/" n ".framework/" n

// an exported NSString constant (FBSOpenApplicationOptionKey..., ...) by name, else the fallback
static NSString* constant(const char* name, NSString* fallback) {
	NSString* __unsafe_unretained* p = (NSString* __unsafe_unretained*)dlsym(RTLD_DEFAULT, name);
	return p && *p ? *p : fallback;
}

// The initializers of the classes looked up by name, declared so ARC knows them as init methods (they consume the
// alloc'd object, and release it when they fail): through a cast objc_msgSend ARC released it again after a failed
// init (a crash: app_info of an app that is not installed)
typedef struct { double width, height; } size2;
@protocol SBInits
- (instancetype)initWithBundleIdentifier:(NSString*)bid allowPlaceholder:(BOOL)p error:(NSError**)e;
- (instancetype)initWithBundleIdentifier:(NSString*)bid;
- (instancetype)initWithURL:(NSURL*)url;
- (instancetype)initWithSize:(size2)size scale:(double)scale;
- (instancetype)initWithLatitude:(double)lat longitude:(double)lon;
- (instancetype)initWithExplanation:(NSString*)why;
- (instancetype)initWithPredicate:(id)pred context:(id)ctx;
- (instancetype)initWithDelegate:(id)delegate;
- (instancetype)initWithTarget:(id)target context:(id)ctx;
@end
static id<SBInits> alloc_(NSString* name) { return (id<SBInits>)[cls(name) alloc]; }

// ---- answers: an NSError as the Bridge makes them

static NSError* posixError(long code, NSString* desc, NSString* reason) {
	NSMutableDictionary* u = [NSMutableDictionary dictionary];
	if (desc) u[NSLocalizedDescriptionKey] = desc;
	if (reason) u[NSLocalizedFailureReasonErrorKey] = reason;
	return [NSError errorWithDomain:NSPOSIXErrorDomain code:code userInfo:u];
}

// what one routine answers: its objects (nil: none) and int / plain value
typedef struct {
	int32_t kr;
	__unsafe_unretained id obj0;
	__unsafe_unretained id obj1;
	int32_t i;
	uint64_t value;
} answer;

#define ROUTINE(name) static void rt_##name(hs_args* a, answer* r, NSMutableArray* keep)
// keep: objects the answer points at live until it is archived (the answer's fields are unretained)
#define ANSWER(slot, ...) do { id _o = (__VA_ARGS__); if (_o) [keep addObject:_o]; r->slot = _o; } while (0)

// ---- the request's object: an NSKeyedArchiver secure archive, as CoreSimulatorUtilities' sim_securelyArchived...

static NSSet* archiveClasses(void) {
	static NSSet* s;
	static dispatch_once_t once;
	dispatch_once(&once, ^{
		s = [NSSet setWithObjects:NSDictionary.class, NSArray.class, NSString.class, NSNumber.class, NSError.class, NSData.class,
			NSDate.class, NSURL.class, NSSet.class, NSNull.class, NSUUID.class, NSMutableDictionary.class, NSMutableArray.class, nil];
	});
	return s;
}

static id unarchive(hs_args* a) {
	if (!a->obj || !a->obj_len) return nil;
	NSError* e = nil;
	NSData* d = [NSData dataWithBytesNoCopy:(void*)a->obj length:a->obj_len freeWhenDone:NO];
	id o = [NSKeyedUnarchiver unarchivedObjectOfClasses:archiveClasses() fromData:d error:&e];
	if (!o) LOG("obj_from_wire: %s", e.description.UTF8String);
	return o;
}

static NSData* archive(id o) {
	if (!o) return nil;
	NSError* e = nil;
	NSData* d = [NSKeyedArchiver archivedDataWithRootObject:o requiringSecureCoding:YES error:&e];
	if (!d) LOG("obj_to_wire: %s", e.description.UTF8String);
	return d;
}

// a request object's values, by class (a value of another class reads as absent)
static NSNumber* number(id v) { return [v isKindOfClass:NSNumber.class] ? v : nil; }
static BOOL truth(id v) { return [number(v) boolValue]; }
static id ofClass(id v, Class c) { return [v isKindOfClass:c] ? v : nil; }

static NSString* str(hs_args* a, int k) { return [NSString stringWithUTF8String:a->s[k]] ?: @""; }

#include "apps.m"
#include "settings.m"

// ---- the routines by id (hswire.h's table order)

typedef void (*routine_fn)(hs_args*, answer*, NSMutableArray*);
static const routine_fn routines[HS_COUNT] = {
	rt_keyboard_layout_set_lang, rt_open_url, rt_add_photo, rt_install_app, rt_install_app_with_info, rt_uninstall_app,
	rt_launch_app, rt_darwin_notification_post, rt_darwin_notification_set_state, rt_darwin_notification_get_state,
	rt_icloud_sync, rt_list_apps, rt_app_info, rt_add_video, rt_ids_relay_connect, rt_ids_relay_disconnect,
	rt_ids_relay_unpair, rt_ids_relay_set_active, rt_ids_relay_remove_unpaired, rt_terminate_app, rt_add_media,
	rt_boot_status, rt_get_status_bar_overrides, rt_set_status_bar_overrides, rt_set_carplay_state,
	rt_get_user_interface_style, rt_set_user_interface_style, rt_send_push_notification, rt_set_privacy_access,
	rt_reset_privacy_access, rt_add_certificate, rt_reset_keychain, rt_install_app_data_container,
	rt_get_increase_contrast_enabled, rt_set_increase_contrast_enabled, rt_get_content_size_category,
	rt_set_content_size_category, rt_keyboard_set_enabled, rt_get_ca_debug_option, rt_set_ca_debug_option,
	rt_get_available_location_scenarios, rt_clear_location, rt_set_location_scenario, rt_set_location_scenario_path,
	rt_set_location_lat_lon, rt_set_backlight_active, rt_set_location_waypoints, rt_is_os_feature_enabled,
	rt_send_signal, rt_app_icon, rt_set_dynamic_island_suppressed,
};

// one request: parse (Apple's stub checks), run, reply to its send-once port, release what the request carried
static void handle(mach_msg_header_t* h) {
	const hs_routine* rt = hs_by_id(h->msgh_id);
	hs_args a;
	hs_reply rep = { 0 };
	NSData* datas[2] = { nil, nil };
	uint8_t out[0x100];
	@autoreleasepool {
		int err = rt ? hs_parse_request(h, h->msgh_size, rt, &a) : HS_MIG_BAD_ID;
		if (err) {
			LOG("request %d refused: %d", h->msgh_id, err);
			rep.kr = err;
		} else {
			answer r = { 0 };
			NSMutableArray* keep = [NSMutableArray array];
			uint64_t t0 = clock_gettime_nsec_np(CLOCK_MONOTONIC);
			// an Objective-C exception in a routine (a request object of the wrong shape: a dictionary where a number
			// was expected, ...) answers EINVAL instead of ending the process with every other request in it
			@try {
				routines[rt->id - HS_BASE](&a, &r, keep);
			} @catch (id e) {
				NSString* why = [e respondsToSelector:@selector(reason)] ? [e reason] : [e description];
				LOG("%s: exception: %s", rt->name, why.UTF8String);
				NSError* err = posixError(EINVAL, @"Invalid request", why);
				[keep addObject:err];
				r = (answer){ 0 };
				r.obj0 = err;
				if (strchr(rt->out, 'o') == NULL) r.kr = KERN_INVALID_ARGUMENT;
			}
			LOG("%s: kr %d%s%s (%llu ms)", rt->name, r.kr, r.obj0 ? " " : "",
				r.obj0 ? [[r.obj0 description] substringToIndex:MIN((NSUInteger)300, [[r.obj0 description] length])].UTF8String : "",
				(unsigned long long)((clock_gettime_nsec_np(CLOCK_MONOTONIC) - t0) / 1000000));
			if (r.obj1) LOG("%s: and %.300s", rt->name, [r.obj1 description].UTF8String);
			rep.kr = r.kr;
			rep.i = r.i;
			rep.value = r.value;
			id objs[2] = { r.obj0, r.obj1 };
			// an error RetCode is the bare reply (no objects); no reply port: nothing to send them to
			for (int k = 0; k < 2 && !r.kr && h->msgh_remote_port; k++) {
				datas[k] = archive(objs[k]);
				if (!datas[k].length) continue;
				// out of line, given to the receiver (deallocate: TRUE in the descriptor), as the Bridge's obj_to_wire
				vm_address_t addr = 0;
				if (vm_allocate(mach_task_self(), &addr, datas[k].length, VM_FLAGS_ANYWHERE) != KERN_SUCCESS) continue;
				memcpy((void*)addr, datas[k].bytes, datas[k].length);
				rep.obj[k] = (const void*)addr;
				rep.obj_len[k] = (uint32_t)datas[k].length;
			}
		}
	}
	size_t n = hs_build_reply(out, sizeof out, h, rt ? rt : &hs_routines[0], &rep);
	mach_msg_header_t* o = (mach_msg_header_t*)out;
	o->msgh_local_port = MACH_PORT_NULL;
	kern_return_t kr = o->msgh_remote_port ? sb_mach_msg(o, MACH_SEND_MSG | MACH_SEND_TIMEOUT, (mach_msg_size_t)n, 0, MACH_PORT_NULL, 5000, MACH_PORT_NULL)
		: MACH_SEND_INVALID_DEST;
	if (kr != MACH_MSG_SUCCESS) {
		LOG("reply to %d not sent: 0x%x", h->msgh_id, kr);
		// as libdispatch's MIG server: a reply that timed out came back to this process (its right and its objects'
		// memory at the addresses the kernel wrote into it), one to a dead port was not taken; both are destroyed from
		// the message itself (the original addresses may be gone already)
		if (kr == MACH_SEND_INVALID_DEST || kr == MACH_SEND_TIMED_OUT) sb_mach_msg_destroy(o);
	}
	// the rest of the request (its object's memory, any other right or voucher it carried), as MIG servers do: the
	// reply right is gone (moved into the reply, or released above)
	h->msgh_remote_port = MACH_PORT_NULL;
	h->msgh_local_port = MACH_PORT_NULL;
	sb_mach_msg_destroy(h);
}

static void* serve(void* arg) {
	mach_port_t port = (mach_port_t)(uintptr_t)arg;
	dispatch_queue_t q = dispatch_queue_create("com.x86sim.simbridge.host_support",
		dispatch_queue_attr_make_with_autorelease_frequency(DISPATCH_QUEUE_CONCURRENT, DISPATCH_AUTORELEASE_FREQUENCY_WORK_ITEM));
	mach_msg_size_t cap = 0x2000;
	for (;;) {
		mach_msg_header_t* h = malloc(cap);
		kern_return_t kr = sb_mach_msg(h, MACH_RCV_MSG | MACH_RCV_LARGE, 0, cap, port, MACH_MSG_TIMEOUT_NONE, MACH_PORT_NULL);
		if (kr == MACH_RCV_TOO_LARGE) {   // still queued: again with room for it
			cap = h->msgh_size + 0x100;
			free(h);
			continue;
		}
		if (kr != MACH_MSG_SUCCESS) {
			free(h);
			LOG("receive: 0x%x", kr);
			usleep(100000);
			continue;
		}
		dispatch_async(q, ^{
			handle(h);
			free(h);
		});
	}
	return NULL;
}

int main(void) {
	@autoreleasepool {
		setvbuf(stderr, NULL, _IOLBF, 0);
		signal(SIGPIPE, SIG_IGN);
		mach_port_t port = MACH_PORT_NULL;
		kern_return_t kr = bootstrap_check_in(bootstrap_port, "com.apple.CoreSimulator.host_support", &port);
		if (kr) {
			LOG("Error checking in with com.apple.CoreSimulator.host_support service: %d", kr);
			return 1;
		}
		framework(PF("FrontBoardServices"));
		framework(PF("RunningBoardServices"));
		framework(FW("MobileCoreServices"));
		LOG("ready: com.apple.CoreSimulator.host_support (x86Sim's stand-in for CoreSimulatorBridge)");
		pthread_t t;
		pthread_create(&t, NULL, serve, (void*)(uintptr_t)port);
		pthread_detach(t);
		// the main queue serves what must run there (keyboard, GraphicsServices); CoreLocation delivers on it
		for (;;) @autoreleasepool { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 60, false); }
	}
}
