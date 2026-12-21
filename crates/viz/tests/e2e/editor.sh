#!/usr/bin/env sh
mode=$1
shift
case "$mode" in
  rewrite-fixed)
    printf 'edited via editor\nsecond line' > "$1"
    ;;
  check)
    expected=$1
    result=$2
    file=$3
    case "$(cat "$DRAFT_PATH")" in
      *"$EXPECT_DRAFT"*) ;;
      *) exit 9 ;;
    esac
    if [ "$(cat "$file")" != "$expected" ]; then
      exit 8
    fi
    printf '%s' "$result" > "$file"
    ;;
  fail-after-write)
    printf '%s' "$1" > "$2"
    exit 3
    ;;
  *)
    exit 2
    ;;
esac
