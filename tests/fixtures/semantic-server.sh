# Offline LSP server for check-server. The first argument controls the delta.
set -eu
line=0
while read -r header; do
    length=$(printf '%s' "$header" | tr -dc '0-9')
    read -r blank
    request=$(dd bs=1 count="$length" 2>/dev/null)
    case "$request" in
        *'"method":"initialize"'*)
            result='{"capabilities":{"textDocumentSync":2,"semanticTokensProvider":{"legend":{"tokenTypes":["variable"],"tokenModifiers":[]},"full":{"delta":true}}}}'
            ;;
        *'"method":"textDocument/didChange"'*) line=1; continue ;;
        *'"method":"textDocument/semanticTokens/full"'*)
            result='{"resultId":"base","data":['"$line"',0,1,0,0]}'
            ;;
        *'"method":"textDocument/semanticTokens/full/delta"'*)
            case "$request" in
                *'"previousResultId":"base"'*) ;;
                *) exit 2 ;;
            esac
            case "$1" in
                valid) result='{"edits":[{"start":0,"deleteCount":1,"data":[1]}]}' ;;
                offset) result='{"edits":[{"start":1,"deleteCount":1,"data":[1]}]}' ;;
                length) result='{"edits":[{"start":0,"deleteCount":2,"data":[1]}]}' ;;
                bounds) result='{"edits":[{"start":5,"deleteCount":1}]}' ;;
                overlap) result='{"edits":[{"start":0,"deleteCount":2,"data":[1,0]},{"start":1,"deleteCount":1,"data":[0]}]}' ;;
                fallback) result='{"data":[1,0,1,0,0]}' ;;
            esac
            ;;
        *'"method":"shutdown"'*) result=null ;;
        *'"method":"exit"'*) exit 0 ;;
        *) continue ;;
    esac
    id=$(printf '%s' "$request" | sed 's/.*"id":\([0-9]*\).*/\1/')
    body='{"jsonrpc":"2.0","id":'"$id"',"result":'"$result"'}'
    printf 'Content-Length: %d\r\n\r\n%s' "${#body}" "$body"
done
