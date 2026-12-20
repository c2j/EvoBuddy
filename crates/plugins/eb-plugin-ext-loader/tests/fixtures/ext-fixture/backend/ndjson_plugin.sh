#!/bin/sh
# Minimal NDJSON JSON-RPC fixture for the ext-loader tests. Speaks just enough
# of the protocol: echoes the request id back on every response, sleeps on
# "slow", floods stderr on "flood", emits one notification on "emit", answers
# the file-reference commands, forwards the host.action commands, exits on
# "exit", and exits with the pipe left open on "leak".
id_of() {
    printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'
}
# The host spills large params, so the frame may carry a reference instead of
# the payload. The ref is the only member named "path" in these commands.
ref_path_of() {
    printf '%s' "$1" | sed -n 's/.*"path":"\([^"]*\)".*/\1/p'
}
bytes_of() {
    wc -c < "$1" | tr -d ' '
}
while IFS= read -r line; do
    id=$(id_of "$line")
    case "$line" in
        *system.init*)
            spool_dir=$(printf '%s' "$line" | sed -n 's/.*"spool_dir":"\([^"]*\)".*/\1/p')
            printf '{"jsonrpc":"2.0","id":%s,"result":{"supported_protocol":1}}\n' "$id"
            ;;
        *'"cmd":"flood"'*)
            i=0
            while [ "$i" -lt 4000 ]; do
                printf 'stderr noise line %s padding padding padding padding\n' "$i" >&2
                i=$((i + 1))
            done
            printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true,"flooded":true}}\n' "$id"
            ;;
        *'"cmd":"slow"'*)
            # Answer from a subshell so the plugin itself is concurrent: the
            # host must multiplex ids for this to work at all.
            ( sleep 1; printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true,"slow":true}}\n' "$id" ) &
            ;;
        *'"cmd":"emit"'*)
            printf '{"jsonrpc":"2.0","method":"event.emit","params":{"topic":"fixture.ping","payload":{"n":1}}}\n'
            printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
            ;;
        *'"cmd":"big_echo"'*)
            path=$(ref_path_of "$line")
            if [ -n "$path" ]; then
                # The reader owns the spill: claim it, then delete it.
                bytes=$(bytes_of "$path")
                rm -f "$path"
                printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true,"spilled":true,"bytes":%s}}\n' \
                    "$id" "$bytes"
            else
                printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true,"spilled":false,"bytes":0}}\n' "$id"
            fi
            ;;
        *'"cmd":"big_result"'*)
            file="$spool_dir/plugin-result.json"
            printf '{"blob":"' > "$file"
            head -c 3000000 /dev/zero | tr '\0' 'a' >> "$file"
            printf '"}' >> "$file"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"$eb_file":{"path":"%s","bytes":%s}}}\n' \
                "$id" "$file" "$(bytes_of "$file")"
            ;;
        *'"cmd":"big_event"'*)
            file="$spool_dir/plugin-event.json"
            printf '{"blob":"' > "$file"
            head -c 2000000 /dev/zero | tr '\0' 'b' >> "$file"
            printf '"}' >> "$file"
            printf '{"jsonrpc":"2.0","method":"event.emit","params":{"topic":"fixture.big","payload":{"$eb_file":{"path":"%s","bytes":%s}}}}\n' \
                "$file" "$(bytes_of "$file")"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
            ;;
        *'"cmd":"ref_outside"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"$eb_file":{"path":"/etc/hosts","bytes":%s}}}\n' \
                "$id" "$(bytes_of /etc/hosts)"
            ;;
        *'"cmd":"ref_bad_bytes"'*)
            file="$spool_dir/plugin-short.json"
            printf '{"blob":"abc"}' > "$file"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"$eb_file":{"path":"%s","bytes":%s}}}\n' \
                "$id" "$file" "$(( $(bytes_of "$file") + 4096 ))"
            ;;
        *'"cmd":"ref_bad_event"'*)
            printf '{"jsonrpc":"2.0","method":"event.emit","params":{"topic":"fixture.bad","payload":{"$eb_file":{"path":"/etc/hosts","bytes":%s}}}}\n' \
                "$(bytes_of /etc/hosts)"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
            ;;
        *'"cmd":"host_invoke"'*)
            # Send a controlled host.invoke request back to the host, then read
            # its reply and bubble it up through the original command response.
            capability=$(printf '%s' "$line" | sed -n 's/.*"capability":"\([^"]*\)".*/\1/p')
            printf '{"jsonrpc":"2.0","id":9001,"method":"host.invoke","params":{"capability":"%s","args":{"n":7}}}\n' "$capability"
            IFS= read -r reply
            printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true,"host_reply":%s}}\n' "$id" "$reply"
            ;;
        *'"cmd":"action_draft"'*)
            printf '{"jsonrpc":"2.0","method":"host.action","params":{"type":"draft_chat_prompt","prompt":"从后端预填"}}\n'
            printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
            ;;
        *'"cmd":"action_open"'*)
            printf '{"jsonrpc":"2.0","method":"host.action","params":{"type":"open_eb_action","uri":"eb-action://workbench/fixture-plugin?job=1"}}\n'
            printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
            ;;
        *'"cmd":"action_unknown"'*)
            printf '{"jsonrpc":"2.0","method":"host.action","params":{"type":"open_url","uri":"https://example.com"}}\n'
            printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
            ;;
        *'"cmd":"action_hollow"'*)
            # A known type with no usable payload must be rejected, not queued.
            printf '{"jsonrpc":"2.0","method":"host.action","params":{"type":"draft_chat_prompt"}}\n'
            printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
            ;;
        *'"cmd":"boom"'*)
            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32001,"message":"boom"}}\n' "$id"
            ;;
        *'"cmd":"unknown_cmd"'*)
            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"Method not found"}}\n' "$id"
            ;;
        *'"cmd":"exit"'*)
            exit 0
            ;;
        *'"cmd":"leak"'*)
            # Exit while a child of ours still holds the stdout pipe open, so the
            # host's reader never sees EOF. The process is gone either way.
            ( sleep 5 ) &
            exit 0
            ;;
        *)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
            ;;
    esac
done
