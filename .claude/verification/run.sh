#!/usr/bin/env bash
# What the check.sh of verify-chat-privacy and verify-chat-delivery share.
#
#   check.sh              every scenario, and what changed in the code since the last sync
#   check.sh <scenario>   one scenario, with the steps of its known findings
#   check.sh self-test    whether the check still catches deliberate mistakes in a copy of the code
#   check.sh drift        only what changed in the code
#
# Exit status: 0 as expected, 1 a rule is broken in a new way, 2 the check itself failed, 3 a known finding is gone.
set -uo pipefail
what=$1 skill=$2
shift 2
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel) || exit 2
target=$here/target

drift() {
  local sync files
  # shellcheck disable=SC2016 # The backquotes are those of the file.
  sync=$(sed -n 's/^Sync commit: `\([0-9a-f]*\)`.*/\1/p' "$skill/SKILL.md")
  # shellcheck disable=SC2016
  mapfile -t files < <(sed -n 's/^Covered: `\(.*\)`.*/\1/p' "$skill/SKILL.md")
  if [[ -z $sync || ${#files[@]} == 0 ]] || ! git -C "$repo" cat-file -e "$sync^{commit}" 2>/dev/null; then
    echo "DRIFT UNKNOWN: SKILL.md names no commit or files that this repository has."
  elif git -C "$repo" diff --quiet "$sync" -- "${files[@]}"; then
    echo "The covered files are as they were at ${sync:0:7}."
  else
    echo "CHANGED since ${sync:0:7}. The results below are for the code as it is now. See \"When the code changed\" in SKILL.md."
    git -C "$repo" diff --stat "$sync" -- "${files[@]}"
  fi
}

build() { # root of a copy of the repository
  cargo build --quiet --locked --manifest-path "$1/.claude/verification/Cargo.toml" --target-dir "$target" --bin "$what"
}

self_test() {
  local copy=$target/self-test name scenario rule file script before seen result=0
  while IFS=$'\t' read -r name scenario rule file script; do
    [[ $name == \#* ]] && continue
    rm -rf "$copy" && mkdir -p "$copy" || return 2
    # New times (-m), or Cargo takes the code of the last mistake for this one's.
    (cd "$repo" && git ls-files -z --cached --others --exclude-standard | tar -c --null -T - --ignore-failed-read 2>/dev/null) |
      tar -xm -C "$copy" || return 2
    before=$(cksum <"$copy/$file")
    sed -i "$script" "$copy/$file"
    if [[ $(cksum <"$copy/$file") == "$before" ]]; then
      echo "NOT TRIED: $name. Its place in $file is gone; correct faults.tsv."
      result=2
    elif ! build "$copy"; then
      echo "NOT TRIED: $name. It does not compile; correct faults.tsv."
      result=2
    elif seen=$("$target/debug/$what" "$scenario"); [[ $seen == *"BROKEN: $rule,"* ]]; then
      echo "caught: $name"
    else
      echo "MISSED: $name"
      result=2
    fi
  done <"$skill/faults.tsv"
  rm -rf "$copy"
  return "$result"
}

[[ ${1:-} == drift ]] && { drift; exit; }
command -v cargo >/dev/null || { echo "This needs Cargo." >&2; exit 2; }
if [[ -z ${PROTOC:-} ]] && ! command -v protoc >/dev/null; then
  PROTOC=$(nix build --no-link --print-out-paths --inputs-from "$repo" nixpkgs#protobuf)/bin/protoc ||
    { echo "This needs protoc (on Fedora: sudo dnf install protobuf-compiler), or Nix." >&2; exit 2; }
  export PROTOC
fi
[[ ${1:-} == self-test ]] && { self_test; exit; }
build "$repo" || exit 2
drift
echo
"$target/debug/$what" "$@"
status=$?
((status == 0 || status == 1 || status == 3)) || { echo "THE CHECK IS BROKEN: it ended with $status." >&2; exit 2; }
exit "$status"
