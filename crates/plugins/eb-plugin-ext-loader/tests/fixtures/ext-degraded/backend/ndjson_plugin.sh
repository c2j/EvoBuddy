#!/bin/sh
# A plugin that speaks a foreign protocol version and claims only what the
# baseline needs. The host must degrade it rather than kill it: the page and
# `rpc.invoke`/`event.emit` keep working, while `file.ref` and `host.action` are
# refused. Used by the downgrade tests in src/runtime.rs.
id_of() {
    printf '%s' "$1" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p'
}
bytes_of() {
    wc -c < "$1" | tr -d ' '
}
while IFS= read -r line; do
    id=$(id_of "$line")
    case "$line" in
        *system.init*)
            spool_dir=$(printf '%s' "$line" | sed -n 's/.*"spool_dir":"\([^"]*\)".*/\1/p')
            printf '{"jsonrpc":"2.0","id":%s,"result":{"supported_protocol":99,"capabilities":["rpc.invoke","event.emit","file.ref","host.action"]}}\n' "$id"
            ;;
        *'"cmd":"big_result"'*)
            # The plugin still tries the file-ref channel; the host must refuse
            # to open it because the handshake did not grant file.ref.
            file="$spool_dir/never-claimed.json"
            printf '{"blob":"' > "$file"
            head -c 2000000 /dev/zero | tr '\0' 'a' >> "$file"
            printf '"}' >> "$file"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"$eb_file":{"path":"%s","bytes":%s}}}\n' \
                "$id" "$file" "$(bytes_of "$file")"
            ;;
        *'"cmd":"action_draft"'*)
            printf '{"jsonrpc":"2.0","method":"host.action","params":{"type":"draft_chat_prompt","prompt":"降级插件不该预填任何东西"}}\n'
            printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
            ;;
        *)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
            ;;
    esac
done
