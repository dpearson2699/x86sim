// x86Sim: host/simbridge/hswire.h against Apple's CoreSimulatorBridge (CoreSimulator 1174.21, iphoneos): the request
// sizes its MIG server stubs compare msgh_size with, the largest reply each routine sends (its routine descriptors'
// max_reply_msg), the descriptor flags word they write (0x01000101), the order of a reply's ints and OOL counts (launch_app:
// pid at 0x34, count at 0x38), and the stubs' rejections (-304 / -300). Built and run natively on Linux:
//   cc -O1 -Wall -I host/simbridge -o wire_test tests/simbridge/wire_test.c && ./wire_test   (tests/simbridge/run.sh)
#include <stdio.h>
#include <stdlib.h>
#include "hswire.h"

// msgh_size each stub requires (verified: `cmp w8, #...` after `ldr w8, [x0, #0x4]` in each stub)
static const unsigned req_size[HS_COUNT] = {
	0x820, 0x820, 0x820, 0x838, 0x838, 0x838, 0x838, 0x820, 0x828, 0x820,   // 1000-1009
	0x18, 0x18, 0x820, 0x820, 0x820, 0x820, 0x820, 0x820, 0x38, 0x820,      // 1010-1019
	0x38, 0x18, 0x18, 0x38, 0x24, 0x18, 0x38, 0x38, 0x1024, 0x1020,         // 1020-1029
	0x824, 0x18, 0x820, 0x18, 0x38, 0x18, 0x38, 0x28, 0x24, 0x28,           // 1030-1039
	0x18, 0x18, 0x820, 0x820, 0x30, 0x24, 0x50, 0x1020, 0x28, 0x838,        // 1040-1049
	0x24,                                                                   // 1050
};
// max_reply_msg of each routine descriptor (the subsystem table at 0x100044bb0)
static const unsigned rep_max[HS_COUNT] = {
	36, 56, 56, 56, 76, 56, 60, 36, 36, 44,
	56, 76, 76, 56, 56, 56, 56, 56, 56, 56,
	56, 60, 56, 56, 56, 56, 56, 56, 56, 56,
	56, 56, 56, 56, 56, 56, 56, 56, 40, 36,
	56, 56, 56, 56, 56, 56, 56, 40, 56, 76,
	56,
};

static int fails;
#define CHECK(c, ...) do { if (!(c)) { fails++; printf("FAIL %s:%d: ", __FILE__, __LINE__); printf(__VA_ARGS__); printf("\n"); } } while (0)

static uint8_t buf[0x2000], out[0x200];

int main(void) {
	int checks = 0;
	for (int k = 0; k < HS_COUNT; k++) {
		const hs_routine* r = &hs_routines[k];
		CHECK(r->id == HS_BASE + k, "%s: id %d", r->name, r->id);
		CHECK(hs_by_id(r->id) == r && hs_by_name(r->name) == r, "%s: lookup", r->name);
		CHECK(hs_request_size(r) == req_size[k], "%s: request 0x%zx, Apple's stub wants 0x%x", r->name, hs_request_size(r), req_size[k]);
		const int complex_ = strchr(r->out, 'o') != NULL;
		CHECK(hs_reply_size(r, complex_) == rep_max[k], "%s: reply %zu, Apple's max %u", r->name, hs_reply_size(r, complex_), rep_max[k]);
		// every request built for the routine parses back to its arguments
		hs_args a = { 0 }, b;
		static const char payload[] = "bplist00 archive";
		a.s[0] = "com.example.one"; a.s[1] = "second";
		a.i[0] = 7; a.i[1] = -2; a.q = 0x1122334455667788ull; a.d[0] = 37.5; a.d[1] = -122.25; a.d[2] = 3.0;
		a.obj = payload; a.obj_len = sizeof payload;
		size_t n = hs_build_request(buf, sizeof buf, r, 0x1513 /* COPY_SEND | MAKE_SEND_ONCE << 8 */, &a);
		CHECK(n == req_size[k], "%s: built %zu", r->name, n);
		CHECK(hs_parse_request(buf, n, r, &b) == 0, "%s: own request refused", r->name);
		CHECK(b.ns == hs_count(r->in, 's') && b.ni == hs_count(r->in, 'i') && b.nd == hs_count(r->in, 'd'), "%s: argument counts", r->name);
		for (int s = 0; s < b.ns; s++) CHECK(!strcmp(b.s[s], a.s[s]), "%s: string %d", r->name, s);
		for (int s = 0; s < b.ni; s++) CHECK(b.i[s] == a.i[s], "%s: int %d", r->name, s);
		for (int s = 0; s < b.nd; s++) CHECK(b.d[s] == a.d[s], "%s: double %d", r->name, s);
		if (strchr(r->in, 'q')) CHECK(b.q == a.q, "%s: u64", r->name);
		if (strchr(r->in, 'o')) CHECK(b.obj == (const void*)payload && b.obj_len == sizeof payload, "%s: object", r->name);
		// Apple's rejections
		CHECK(hs_parse_request(buf, n, r, &b) == 0, "-");
		uint32_t sz = hs_rd32(buf + 4);
		hs_wr32(buf + 4, sz + 4);
		CHECK(hs_parse_request(buf, n + 4, r, &b) == HS_MIG_BAD_ARGUMENTS, "%s: wrong size accepted", r->name);
		hs_wr32(buf + 4, sz);
		hs_wr32(buf, hs_rd32(buf) ^ HS_COMPLEX);
		CHECK(hs_parse_request(buf, n, r, &b) == HS_MIG_BAD_ARGUMENTS, "%s: wrong complex bit accepted", r->name);
		hs_wr32(buf, hs_rd32(buf) ^ HS_COMPLEX);
		if (strchr(r->in, 'o')) {
			buf[HS_HDR + 4 + 11] = 2;   // MACH_MSG_OOL_PORTS_DESCRIPTOR
			CHECK(hs_parse_request(buf, n, r, &b) == HS_MIG_TYPE_ERROR, "%s: descriptor type", r->name);
			buf[HS_HDR + 4 + 11] = 1;
			hs_wr32(buf + n - 4, a.obj_len + 1);
			CHECK(hs_parse_request(buf, n, r, &b) == HS_MIG_TYPE_ERROR, "%s: count != size accepted", r->name);
			hs_wr32(buf + n - 4, a.obj_len);
			hs_wr32(buf + HS_HDR, 2);
			CHECK(hs_parse_request(buf, n, r, &b) == HS_MIG_BAD_ARGUMENTS, "%s: two descriptors accepted", r->name);
			hs_wr32(buf + HS_HDR, 1);
		}
		if (strchr(r->in, 's')) {
			size_t so = HS_HDR + (strchr(r->in, 'o') ? 4 + HS_OOL : 0) + HS_NDR;
			memset(buf + so, 'x', HS_STR);
			CHECK(hs_parse_request(buf, n, r, &b) == HS_MIG_BAD_ARGUMENTS, "%s: unterminated string accepted", r->name);
		}
		// the reply: complex with the objects, else plain; an error is always the bare 0x24
		hs_reply rep = { 0 };
		rep.obj[0] = payload; rep.obj_len[0] = sizeof payload; rep.i = 4242; rep.value = 0xabcdef0123ull;
		hs_wr32(buf + 8, 0x1203);   // the reply port's name as received
		size_t rn = hs_build_reply(out, sizeof out, buf, r, &rep);
		CHECK(rn == rep_max[k], "%s: reply size %zu", r->name, rn);
		CHECK(hs_rd32(out + 4) == rn && hs_rd32(out + 8) == 0x1203 && (int)hs_rd32(out + 0x14) == r->id + 100, "%s: reply header", r->name);
		CHECK((hs_rd32(out) & 0x1f) == 0x13 /* the request's remote bits: COPY_SEND here */, "%s: reply bits 0x%x", r->name, hs_rd32(out));
		if (complex_) {
			CHECK(hs_rd32(out) & HS_COMPLEX, "%s: complex", r->name);
			CHECK(hs_rd32(out + HS_HDR) == (uint32_t)hs_count(r->out, 'o'), "%s: descriptor count", r->name);
			CHECK(hs_rd32(out + HS_HDR + 4 + 8) == HS_OOL_FLAGS, "%s: flags 0x%x", r->name, hs_rd32(out + HS_HDR + 4 + 8));
			CHECK(hs_rd32(out + HS_HDR + 4 + 12) == sizeof payload, "%s: descriptor size", r->name);
			CHECK(hs_rd32(out + rn - 4 * hs_count(r->out, 'o')) == sizeof payload, "%s: count after ints", r->name);
		} else {
			CHECK(!(hs_rd32(out) & HS_COMPLEX) && hs_rd32(out + 0x20) == 0, "%s: plain", r->name);
		}
		rep.kr = 5;
		CHECK(hs_build_reply(out, sizeof out, buf, r, &rep) == 0x24 && hs_rd32(out + 0x20) == 5 && !(hs_rd32(out) & HS_COMPLEX),
			"%s: error reply", r->name);
		checks++;
	}
	// launch_app's reply: desc 0x1c, NDR 0x2c, pid 0x34, count 0x38 (the stub's stores)
	{
		const hs_routine* r = hs_by_name("launch_app");
		hs_reply rep = { 0 };
		static const char x[] = "x";
		rep.obj[0] = x; rep.obj_len[0] = 2; rep.i = 321;
		size_t rn = hs_build_reply(out, sizeof out, buf, r, &rep);
		CHECK(rn == 0x3c && hs_rd32(out + 0x34) == 321 && hs_rd32(out + 0x38) == 2 && hs_rd32(out + 0x28) == 2, "launch_app layout");
		// nil answer: descriptor 0 / 0
		rep.obj[0] = NULL;
		rn = hs_build_reply(out, sizeof out, buf, r, &rep);
		CHECK(rn == 0x3c && hs_rd32(out + 0x28) == 0 && hs_rd32(out + 0x38) == 0, "nil object");
		// get_ca_debug_option: u32 at 0x24 (0x28); darwin_notification_get_state: u64 (0x2c)
		rep.value = 0x100000007ull;
		rn = hs_build_reply(out, sizeof out, buf, hs_by_name("get_ca_debug_option"), &rep);
		CHECK(rn == 0x28 && hs_rd32(out + 0x24) == 7, "u32 value");
		rn = hs_build_reply(out, sizeof out, buf, hs_by_name("darwin_notification_get_state"), &rep);
		uint64_t v;
		memcpy(&v, out + 0x24, 8);
		CHECK(rn == 0x2c && v == 0x100000007ull, "u64 value");
		// set_location_waypoints: the OOL count is last, after the doubles (0x4c)
		hs_args a = { 0 };
		a.obj = x; a.obj_len = 2; a.d[0] = 1; a.d[1] = 2; a.d[2] = 3;
		size_t n = hs_build_request(buf, sizeof buf, hs_by_name("set_location_waypoints"), 0x1513, &a);
		double d2;
		memcpy(&d2, buf + 0x44, 8);
		CHECK(n == 0x50 && hs_rd32(buf + 0x4c) == 2 && d2 == 3, "waypoints layout");
		// an unknown id
		CHECK(hs_by_id(999) == NULL && hs_by_id(1051) == NULL, "ids outside the subsystem");
	}
	printf("%d routines, %s (%d failures)\n", checks, fails ? "FAILED" : "ok", fails);
	return fails != 0;
}
