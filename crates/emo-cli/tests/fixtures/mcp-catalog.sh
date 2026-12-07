#!/bin/sh
# Legacy discovery control: valid protocol, server name and generic tool
# catalog, but no declaration of the same-connection desktop contract.
IFS= read -r init || exit 1
case "$init" in *'"method":"initialize"'*) ;; *) exit 1;; esac
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","serverInfo":{"name":"emo"}}}'
IFS= read -r ready || exit 1
case "$ready" in *'"method":"notifications/initialized"'*) ;; *) exit 1;; esac
IFS= read -r list || exit 1
case "$list" in *'"method":"tools/list"'*) ;; *) exit 1;; esac
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"list_channels"},{"name":"list_conversations"},{"name":"read_messages"},{"name":"wait_messages"},{"name":"cancel_wait"},{"name":"send_message"}]}}'
