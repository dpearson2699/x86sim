// x86Sim: the host_support wire (CoreSimulatorBridge's MIG subsystem 1000, docs/protocols/BRIDGE.md), as plain C with
// fixed offsets: no Mach headers, so the same code is the stand-in's server side (simbridge.m), and builds and is
// tested natively on Linux (tests/simbridge/wire_test.c). Layouts and checks are those of Apple's Bridge (CoreSimulator
// 1174.21): its MIG server stubs check exactly what hs_parse_request checks, in the same order, with the same answers
// (MIG_BAD_ARGUMENTS -304, MIG_TYPE_ERROR -300).
//
// A request: the header (0x18), then when the routine takes an object: the body's descriptor count (1) and one OOL
// descriptor (address 8, flags 4: deallocate copy pad type, size 4); then NDR (8, absent when the routine takes no
// argument at all: the bare header); the inline arguments in order (s 0x800 bytes, NUL within; i 4; q 8; d 8, packed
// at 4-byte alignment); the OOL's count last (it must equal the descriptor's size).
// A reply: plain (header, NDR, RetCode; then a u64 for out 'q', a u32 for out 'u') when the routine answers no object
// or its RetCode is not 0; else complex: the descriptor count, one OOL descriptor per 'o', NDR, the ints ('i'), the
// OOL counts. Reply id = request id + 100.
#ifndef X86SIM_HSWIRE_H
#define X86SIM_HSWIRE_H
#include <stdint.h>
#include <stddef.h>
#include <string.h>

#define HS_BASE 1000
#define HS_COUNT 51
#define HS_STR 0x800
#define HS_HDR 0x18
#define HS_OOL 0x10
#define HS_NDR 8
#define HS_COMPLEX 0x80000000u
#define HS_MIG_TYPE_ERROR (-300)
#define HS_MIG_BAD_ID (-303)
#define HS_MIG_BAD_ARGUMENTS (-304)
#define HS_MIG_NO_REPLY (-305)
// the descriptor's flags word as Apple's stubs write it: deallocate 1, copy 1 (MACH_MSG_VIRTUAL_COPY), pad 0, type 1
// (MACH_MSG_OOL_DESCRIPTOR); a request's is only checked for its type byte
#define HS_OOL_FLAGS 0x01000101u

// in: s a string, i an int, q a u64, d a double, o an object (an OOL NSKeyedArchiver archive);
// out: o an object, i an int (after NDR, complex replies), q a u64 / u a u32 (plain replies)
typedef struct { const char* name; int id; const char* in; const char* out; } hs_routine;

static const hs_routine hs_routines[HS_COUNT] = {
	{ "keyboard_layout_set_lang", 1000, "s", "" },
	{ "open_url", 1001, "s", "o" },
	{ "add_photo", 1002, "s", "o" },
	{ "install_app", 1003, "so", "o" },
	{ "install_app_with_info", 1004, "so", "oo" },
	{ "uninstall_app", 1005, "so", "o" },
	{ "launch_app", 1006, "so", "oi" },
	{ "darwin_notification_post", 1007, "s", "" },
	{ "darwin_notification_set_state", 1008, "sq", "" },
	{ "darwin_notification_get_state", 1009, "s", "q" },
	{ "icloud_sync", 1010, "", "o" },
	{ "list_apps", 1011, "", "oo" },
	{ "app_info", 1012, "s", "oo" },
	{ "add_video", 1013, "s", "o" },
	{ "ids_relay_connect", 1014, "s", "o" },
	{ "ids_relay_disconnect", 1015, "s", "o" },
	{ "ids_relay_unpair", 1016, "s", "o" },
	{ "ids_relay_set_active", 1017, "s", "o" },
	{ "ids_relay_remove_unpaired", 1018, "o", "o" },
	{ "terminate_app", 1019, "s", "o" },
	{ "add_media", 1020, "o", "o" },
	{ "boot_status", 1021, "", "oi" },
	{ "get_status_bar_overrides", 1022, "", "o" },
	{ "set_status_bar_overrides", 1023, "o", "o" },
	{ "set_carplay_state", 1024, "i", "o" },
	{ "get_user_interface_style", 1025, "", "o" },
	{ "set_user_interface_style", 1026, "o", "o" },
	{ "send_push_notification", 1027, "o", "o" },
	{ "set_privacy_access", 1028, "ssi", "o" },
	{ "reset_privacy_access", 1029, "ss", "o" },
	{ "add_certificate", 1030, "si", "o" },
	{ "reset_keychain", 1031, "", "o" },
	{ "install_app_data_container", 1032, "s", "o" },
	{ "get_increase_contrast_enabled", 1033, "", "o" },
	{ "set_increase_contrast_enabled", 1034, "o", "o" },
	{ "get_content_size_category", 1035, "", "o" },
	{ "set_content_size_category", 1036, "o", "o" },
	{ "keyboard_set_enabled", 1037, "ii", "o" },
	{ "get_ca_debug_option", 1038, "i", "u" },
	{ "set_ca_debug_option", 1039, "ii", "" },
	{ "get_available_location_scenarios", 1040, "", "o" },
	{ "clear_location", 1041, "", "o" },
	{ "set_location_scenario", 1042, "s", "o" },
	{ "set_location_scenario_path", 1043, "s", "o" },
	{ "set_location_lat_lon", 1044, "dd", "o" },
	{ "set_backlight_active", 1045, "i", "o" },
	{ "set_location_waypoints", 1046, "oddd", "o" },
	{ "is_os_feature_enabled", 1047, "ss", "u" },
	{ "send_signal", 1048, "ii", "o" },
	{ "app_icon", 1049, "so", "oo" },
	{ "set_dynamic_island_suppressed", 1050, "i", "o" },
};

static inline const hs_routine* hs_by_id(int id) {
	return id >= HS_BASE && id < HS_BASE + HS_COUNT ? &hs_routines[id - HS_BASE] : NULL;
}
static inline const hs_routine* hs_by_name(const char* name) {
	for (int i = 0; i < HS_COUNT; i++) if (!strcmp(hs_routines[i].name, name)) return &hs_routines[i];
	return NULL;
}
static inline int hs_count(const char* f, char c) { int n = 0; for (; *f; f++) n += *f == c; return n; }

static inline uint32_t hs_rd32(const uint8_t* p) { uint32_t v; memcpy(&v, p, 4); return v; }
static inline void hs_wr32(uint8_t* p, uint32_t v) { memcpy(p, &v, 4); }
static inline void hs_wr64(uint8_t* p, uint64_t v) { memcpy(p, &v, 8); }
static const uint8_t hs_ndr[HS_NDR] = { 0, 0, 0, 0, 1, 0, 0, 0 };   // NDR_record: little-endian ints

// the request's size (exact: Apple's stubs compare msgh_size with it)
static inline size_t hs_request_size(const hs_routine* r) {
	const int obj = strchr(r->in, 'o') != NULL;
	size_t n = HS_HDR + (obj ? 4 + HS_OOL : 0) + (*r->in ? HS_NDR : 0);
	for (const char* f = r->in; *f; f++) n += *f == 's' ? HS_STR : *f == 'i' ? 4 : *f == 'o' ? 4 : 8;
	return n;
}
// the reply's size: complex (its objects) or plain (an error, or a routine that answers no object)
static inline size_t hs_reply_size(const hs_routine* r, int complex_) {
	if (!complex_) return HS_HDR + HS_NDR + 4 + (strchr(r->out, 'q') ? 8 : strchr(r->out, 'u') ? 4 : 0);
	const int no = hs_count(r->out, 'o');
	return HS_HDR + 4 + no * HS_OOL + HS_NDR + hs_count(r->out, 'i') * 4 + no * 4;
}

// a request's arguments, by kind in order
typedef struct {
	const char* s[2];
	int32_t i[2];
	uint64_t q;
	double d[3];
	const void* obj;   // the OOL's address (in this process once received) and size
	uint32_t obj_len;
	int ns, ni, nd;
} hs_args;

// Apple's server stub checks, in order: complex bit as the routine wants it, descriptor count 1, msgh_size, the
// descriptor's type, its size = the trailing count (-300 for these two), every string NUL-terminated within 0x800.
static inline int hs_parse_request(const void* msg, size_t len, const hs_routine* r, hs_args* a) {
	const uint8_t* m = (const uint8_t*)msg;
	memset(a, 0, sizeof *a);
	if (len < HS_HDR) return HS_MIG_BAD_ARGUMENTS;
	const int obj = strchr(r->in, 'o') != NULL;
	const uint32_t bits = hs_rd32(m), size = hs_rd32(m + 4);
	if (!!(bits & HS_COMPLEX) != obj) return HS_MIG_BAD_ARGUMENTS;
	if (obj && (len < HS_HDR + 4 || hs_rd32(m + HS_HDR) != 1)) return HS_MIG_BAD_ARGUMENTS;
	if (size != hs_request_size(r) || len < size) return HS_MIG_BAD_ARGUMENTS;
	size_t o = HS_HDR;
	if (obj) {
		const uint8_t* d = m + HS_HDR + 4;
		if (d[11] != 1) return HS_MIG_TYPE_ERROR;
		uint64_t addr;
		memcpy(&addr, d, 8);
		a->obj = (const void*)(uintptr_t)addr;
		a->obj_len = hs_rd32(d + 12);
		if (a->obj_len != hs_rd32(m + size - 4)) return HS_MIG_TYPE_ERROR;
		o += 4 + HS_OOL;
	}
	if (*r->in) o += HS_NDR;
	for (const char* f = r->in; *f; f++) {
		switch (*f) {
		case 's':
			if (!memchr(m + o, 0, HS_STR)) return HS_MIG_BAD_ARGUMENTS;
			a->s[a->ns++] = (const char*)(m + o);
			o += HS_STR;
			break;
		case 'i': memcpy(&a->i[a->ni++], m + o, 4); o += 4; break;
		case 'q': memcpy(&a->q, m + o, 8); o += 8; break;
		case 'd': memcpy(&a->d[a->nd++], m + o, 8); o += 8; break;
		default: break;   // 'o': its count is last, checked above
		}
	}
	return 0;
}

// what a routine answers: its kern_return, its objects (archives; NULL / 0 for nil) and ints, or a plain value
typedef struct {
	int32_t kr;
	const void* obj[2];
	uint32_t obj_len[2];
	int32_t i;
	uint64_t value;
} hs_reply;

// the reply's bytes for the request header `req` (0x18 bytes as received): the reply port and its right as the
// header's remote, id + 100. Answers the size (0 if `cap` is too small).
static inline size_t hs_build_reply(void* buf, size_t cap, const void* req, const hs_routine* r, const hs_reply* rep) {
	const uint8_t* q = (const uint8_t*)req;
	const int complex_ = rep->kr == 0 && strchr(r->out, 'o') != NULL;
	// an error is the bare RetCode (mig_reply_error_t), whatever the routine answers
	const size_t size = rep->kr ? HS_HDR + HS_NDR + 4 : hs_reply_size(r, complex_);
	if (cap < size) return 0;
	uint8_t* m = (uint8_t*)buf;
	memset(m, 0, size);
	// MACH_MSGH_BITS(MACH_MSGH_BITS_REMOTE(request bits), 0): the reply port's right as it came (send-once)
	hs_wr32(m, (hs_rd32(q) & 0x1f) | (complex_ ? HS_COMPLEX : 0));
	hs_wr32(m + 4, (uint32_t)size);
	hs_wr32(m + 8, hs_rd32(q + 8));
	hs_wr32(m + 0x14, hs_rd32(q + 0x14) + 100);
	if (!complex_) {
		memcpy(m + HS_HDR, hs_ndr, HS_NDR);
		hs_wr32(m + 0x20, (uint32_t)rep->kr);
		if (!rep->kr && strchr(r->out, 'q')) hs_wr64(m + 0x24, rep->value);
		else if (!rep->kr && strchr(r->out, 'u')) hs_wr32(m + 0x24, (uint32_t)rep->value);
		return size;
	}
	const int no = hs_count(r->out, 'o');
	hs_wr32(m + HS_HDR, (uint32_t)no);
	size_t o = HS_HDR + 4;
	for (int k = 0; k < no; k++, o += HS_OOL) {
		hs_wr64(m + o, (uint64_t)(uintptr_t)rep->obj[k]);
		hs_wr32(m + o + 8, HS_OOL_FLAGS);
		hs_wr32(m + o + 12, rep->obj[k] ? rep->obj_len[k] : 0);
	}
	memcpy(m + o, hs_ndr, HS_NDR);
	o += HS_NDR;
	if (strchr(r->out, 'i')) { hs_wr32(m + o, (uint32_t)rep->i); o += 4; }
	for (int k = 0; k < no; k++, o += 4) hs_wr32(m + o, rep->obj[k] ? rep->obj_len[k] : 0);
	return size;
}

// a request (the client's side, as CoreSimulator's host_support_mig_* stubs build it): `bits` the header's port
// rights (COPY_SEND remote, MAKE_SEND_ONCE local), ports by the caller. Answers the size (0: too small).
static inline size_t hs_build_request(void* buf, size_t cap, const hs_routine* r, uint32_t bits, const hs_args* a) {
	const size_t size = hs_request_size(r);
	if (cap < size) return 0;
	uint8_t* m = (uint8_t*)buf;
	memset(m, 0, size);
	const int obj = strchr(r->in, 'o') != NULL;
	hs_wr32(m, bits | (obj ? HS_COMPLEX : 0));
	hs_wr32(m + 4, (uint32_t)size);
	hs_wr32(m + 0x14, (uint32_t)r->id);
	size_t o = HS_HDR;
	if (obj) {
		hs_wr32(m + o, 1);
		uint8_t* d = m + o + 4;
		hs_wr64(d, (uint64_t)(uintptr_t)a->obj);
		d[8] = 0;   // deallocate: no
		d[9] = 1;   // copy: MACH_MSG_VIRTUAL_COPY
		d[11] = 1;  // type: MACH_MSG_OOL_DESCRIPTOR
		hs_wr32(d + 12, a->obj_len);
		o += 4 + HS_OOL;
	}
	if (*r->in) { memcpy(m + o, hs_ndr, HS_NDR); o += HS_NDR; }
	int si = 0, ii = 0, di = 0;
	for (const char* f = r->in; *f; f++) {
		switch (*f) {
		case 's': if (a->s[si]) strncpy((char*)m + o, a->s[si], HS_STR - 1); si++; o += HS_STR; break;
		case 'i': memcpy(m + o, &a->i[ii++], 4); o += 4; break;
		case 'q': memcpy(m + o, &a->q, 8); o += 8; break;
		case 'd': memcpy(m + o, &a->d[di++], 8); o += 8; break;
		default: break;
		}
	}
	if (obj) hs_wr32(m + o, a->obj_len);   // the OOL's count, last
	return size;
}

#endif
