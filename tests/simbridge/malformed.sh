#!/bin/bash
# x86Sim: requests with objects of the wrong shape to a booted phone's CoreSimulatorBridge (X86SIM_BRIDGE=standin, or
# Apple's to compare), through host/openurl's raw call ({"cmd": "bridge"}): each must be answered (an error, not a
# crash), and the stand-in must still be the same process at the end (its log gets no second "ready").
# Usage: tests/simbridge/malformed.sh <device data dir>   (e.g. var/device-a64-NAME/data)
D=${1:?usage: malformed.sh <device data dir>}
L=$D/var/log/x86sim-openurl.log
B=$D/var/log/com.apple.CoreSimulator.bridge.log
call() {
	local id=mf$RANDOM$RANDOM n
	n=$(wc -l < "$L")
	printf 'req %s {"cmd":"bridge",%s}\n' $id "$1" > "$D/tmp/x86sim-openurl.$id.new"
	mv "$D/tmp/x86sim-openurl.$id.new" "$D/tmp/x86sim-openurl"
	for i in $(seq 1 60); do
		r=$(tail -n +$((n + 1)) "$L" | grep "^result $id " | head -1)
		[ -n "$r" ] && { echo "${r#result $id }"; return 0; }
		sleep 1
	done
	echo "no answer"
	return 1
}
ready0=$(grep -c "ready:" "$B" 2>/dev/null)
fails=0
while IFS= read -r req; do
	[ -z "$req" ] && continue
	r=$(call "$req")
	case $r in *'"ok":true'*) echo "answered: $req -> ${r:0:160}" ;; *) echo "FAIL: $req -> $r"; fails=$((fails + 1)) ;; esac
done <<'EOF'
"routine":"set_location_waypoints","object":[{},{},{},{}],"ints":[0,0,0]
"routine":"set_location_waypoints","object":["a","b","c","d"],"ints":[0,0,0]
"routine":"set_increase_contrast_enabled","object":{"CurrentMode":{}}
"routine":"set_content_size_category","object":{"CurrentSizeCategory":"large"}
"routine":"set_user_interface_style","object":{"CurrentStyle":[1]}
"routine":"app_icon","strings":["com.apple.mobilesafari"],"object":{"preferredWidth":{},"preferredHeight":"x","preferredScale":[]}
"routine":"launch_app","strings":["com.nope.x"],"object":{"terminate_running_process":{},"wait_for_debugger":"yes","arguments":"x","environment":[]}
"routine":"send_push_notification","object":{"BundleID":{},"Payload":"x"}
"routine":"ids_relay_remove_unpaired","object":[{},1,"not-a-uuid"]
"routine":"add_media","object":[{},1]
"routine":"set_status_bar_overrides","object":["x"]
EOF
ready1=$(grep -c "ready:" "$B" 2>/dev/null)
[ "$ready0" = "$ready1" ] || { echo "FAIL: the Bridge restarted ($ready0 -> $ready1 ready lines)"; fails=$((fails + 1)); }
echo "$fails failures"
[ $fails = 0 ]
