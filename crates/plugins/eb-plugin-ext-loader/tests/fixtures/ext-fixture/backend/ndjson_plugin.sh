#!/bin/sh
# Minimal NDJSON JSON-RPC fixture for the ext-loader tests. Speaks just enough
# of the protocol: echoes the request id back on every response, sleeps on
# "slow", floods stderr on "flood", emits one notification on "emit", and
# exits on "exit".
id_of() {
    printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'
}
while IFS= read -r line; do
    id=$(id_of "$line")
    case "$line" in
        *system.init*)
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
        *'"cmd":"boom"'*)
            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32001,"message":"boom"}}\n' "$id"
            ;;
        *'"cmd":"exit"'*)
            exit 0
            ;;
        *)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
            ;;
    esac
done
