#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "${script_dir}/.." && pwd)"
rust_bin="${1:-${root}/target/debug/pdfbench}"
blood_bin="${2:-${script_dir}/pdfdelta}"
rust_cli="${PDFDELTA_RUST_CLI:-${root}/target/debug/pdfdelta}"
tmp="$(mktemp -d)"
trap 'rm -rf "${tmp}"' EXIT

failures=0
comparisons=0

compare() {
    local label="$1" rust_mode="$2" blood_mode="$3" pdf="$4" password="${5:-}"
    comparisons=$((comparisons + 1))
    local rust_args=("${rust_mode}" "${pdf}")
    local blood_args=("${blood_mode}" "${pdf}")
    if [[ -n "${password}" ]]; then
        rust_args+=("${password}")
        blood_args+=("${password}")
    fi
    set +e
    "${rust_bin}" "${rust_args[@]}" >"${tmp}/rust.out" 2>"${tmp}/rust.err"
    rust_rc=$?
    "${blood_bin}" "${blood_args[@]}" >"${tmp}/blood.out" 2>"${tmp}/blood.err"
    blood_rc=$?
    set -e
    if [[ "${rust_rc}" -ne "${blood_rc}" ]] || ! cmp -s "${tmp}/rust.out" "${tmp}/blood.out" || ! cmp -s "${tmp}/rust.err" "${tmp}/blood.err"; then
        echo "oracle mismatch: ${label} ${pdf} rust_rc=${rust_rc} blood_rc=${blood_rc}" >&2
        failures=$((failures + 1))
    fi
}


compare_inspect() {
    local label="$1" pdf="$2" password="${3:-}"
    comparisons=$((comparisons + 1))
    local password_args=()
    if [[ -n "${password}" ]]; then
        printf '%s\n' "${password}" >"${tmp}/password.txt"
        password_args=(--password-file "${tmp}/password.txt")
    fi
    set +e
    if ((${#password_args[@]})); then
        "${rust_cli}" inspect "${label}" "${password_args[@]}" "${pdf}" >"${tmp}/rust.out" 2>"${tmp}/rust.err"
        rust_rc=$?
        "${blood_bin}" inspect "${label}" "${password_args[@]}" "${pdf}" >"${tmp}/blood.out" 2>"${tmp}/blood.err"
        blood_rc=$?
    else
        "${rust_cli}" inspect "${label}" "${pdf}" >"${tmp}/rust.out" 2>"${tmp}/rust.err"
        rust_rc=$?
        "${blood_bin}" inspect "${label}" "${pdf}" >"${tmp}/blood.out" 2>"${tmp}/blood.err"
        blood_rc=$?
    fi
    set -e
    if [[ "${rust_rc}" -ne "${blood_rc}" ]] || ! cmp -s "${tmp}/rust.out" "${tmp}/blood.out" || ! cmp -s "${tmp}/rust.err" "${tmp}/blood.err"; then
        echo "oracle mismatch: inspect ${label} ${pdf} rust_rc=${rust_rc} blood_rc=${blood_rc}" >&2
        failures=$((failures + 1))
    fi
}


compare_inspect_svg() {
    local pdf="$1" password="${2:-}"
    comparisons=$((comparisons + 1))
    local password_args=()
    if [[ -n "${password}" ]]; then
        printf '%s\n' "${password}" >"${tmp}/password.txt"
        password_args=(--password-file "${tmp}/password.txt")
    fi
    rm -f "${tmp}/rust.svg" "${tmp}/blood.svg"
    set +e
    if ((${#password_args[@]})); then
        "${rust_cli}" inspect --svg "${tmp}/rust.svg" "${password_args[@]}" "${pdf}" >"${tmp}/rust.out" 2>"${tmp}/rust.err"
        rust_rc=$?
        "${blood_bin}" inspect --svg "${tmp}/blood.svg" "${password_args[@]}" "${pdf}" >"${tmp}/blood.out" 2>"${tmp}/blood.err"
        blood_rc=$?
    else
        "${rust_cli}" inspect --svg "${tmp}/rust.svg" "${pdf}" >"${tmp}/rust.out" 2>"${tmp}/rust.err"
        rust_rc=$?
        "${blood_bin}" inspect --svg "${tmp}/blood.svg" "${pdf}" >"${tmp}/blood.out" 2>"${tmp}/blood.err"
        blood_rc=$?
    fi
    set -e
    local svg_equal=1
    if [[ -f "${tmp}/rust.svg" || -f "${tmp}/blood.svg" ]]; then
        cmp -s "${tmp}/rust.svg" "${tmp}/blood.svg" && svg_equal=0 || svg_equal=1
    else
        svg_equal=0
    fi
    if [[ "${rust_rc}" -ne "${blood_rc}" ]] || ! cmp -s "${tmp}/rust.out" "${tmp}/blood.out" || ! cmp -s "${tmp}/rust.err" "${tmp}/blood.err" || [[ "${svg_equal}" -ne 0 ]]; then
        echo "oracle mismatch: inspect --svg ${pdf} rust_rc=${rust_rc} blood_rc=${blood_rc}" >&2
        failures=$((failures + 1))
    fi
}

compare_inspect_svg_collision() {
    local pdf="$1" output="$2"
    comparisons=$((comparisons + 1))
    set +e
    "${rust_cli}" inspect --svg "${output}" "${pdf}" >"${tmp}/rust.out" 2>"${tmp}/rust.err"
    rust_rc=$?
    "${blood_bin}" inspect --svg "${output}" "${pdf}" >"${tmp}/blood.out" 2>"${tmp}/blood.err"
    blood_rc=$?
    set -e
    if [[ "${rust_rc}" -ne "${blood_rc}" ]] || ! cmp -s "${tmp}/rust.out" "${tmp}/blood.out" || ! cmp -s "${tmp}/rust.err" "${tmp}/blood.err"; then
        echo "oracle mismatch: inspect --svg collision ${pdf} rust_rc=${rust_rc} blood_rc=${blood_rc}" >&2
        failures=$((failures + 1))
    fi
}

compare_broken_pipe() {
    local label="$1" rust_mode="$2" blood_mode="$3" pdf="$4"
    comparisons=$((comparisons + 1))
    if ! python3 - "${rust_bin}" "${rust_mode}" "${blood_bin}" "${blood_mode}" "${pdf}" <<'PYEOF'
import subprocess
import sys

rust_bin, rust_mode, blood_bin, blood_mode, pdf = sys.argv[1:6]

def closed_pipe_result(command):
    proc = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    assert proc.stdout is not None
    proc.stdout.close()
    stderr = proc.stderr.read()
    return proc.wait(), stderr

rust = closed_pipe_result([rust_bin, rust_mode, pdf])
blood = closed_pipe_result([blood_bin, blood_mode, pdf])
if rust != blood:
    print(f"broken pipe mismatch rust={rust!r} blood={blood!r}", file=sys.stderr)
    raise SystemExit(1)
PYEOF
    then
        echo "oracle mismatch: broken pipe ${label} ${pdf}" >&2
        failures=$((failures + 1))
    fi
}

compare_pair() {
    local label="$1" old_pdf="$2" new_pdf="$3"
    comparisons=$((comparisons + 1))
    set +e
    "${rust_bin}" flow-tsv-dump "${old_pdf}" >"${tmp}/rust-old.tsv" 2>"${tmp}/rust-old.err" \
        && "${rust_bin}" flow-tsv-dump "${new_pdf}" >"${tmp}/rust-new.tsv" 2>"${tmp}/rust-new.err" \
        && "${rust_bin}" flow-tsv-diff "${tmp}/rust-old.tsv" "${tmp}/rust-new.tsv" >"${tmp}/rust.out" 2>"${tmp}/rust.err"
    rust_rc=$?
    "${blood_bin}" pdfflow-diff "${old_pdf}" "${new_pdf}" >"${tmp}/blood.out" 2>"${tmp}/blood.err"
    blood_rc=$?
    set -e
    if [[ "${rust_rc}" -ne "${blood_rc}" ]] || ! cmp -s "${tmp}/rust.out" "${tmp}/blood.out"; then
        echo "oracle mismatch: ${label} rust_rc=${rust_rc} blood_rc=${blood_rc}" >&2
        failures=$((failures + 1))
    fi
}

while IFS= read -r -d '' pdf; do
    compare object flow-obj-dump pdfobj-dump "${pdf}"
    compare glyph flow-glyph-dump pdfglyph-dump "${pdf}"
    compare token flow-tsv-dump pdftokens-dump "${pdf}"
    compare_inspect --backend-info "${pdf}"
    compare_inspect --objects "${pdf}"
    compare_inspect --glyphs "${pdf}"
    compare_inspect_svg "${pdf}"
done < <(find "${root}/fixtures/external" -mindepth 2 -maxdepth 2 -type f -name '*.pdf' -print0 | sort -z)

compare_inspect --backend-info "${tmp}/missing-input.pdf"

broken_pipe_pdf="${root}/fixtures/external/case1-japanese-typst/old.pdf"
compare_broken_pipe glyph flow-glyph-dump pdfglyph-dump "${broken_pipe_pdf}"
compare_broken_pipe token flow-tsv-dump pdftokens-dump "${broken_pipe_pdf}"

collision_pdf="${root}/fixtures/external/case1-japanese-typst/old.pdf"
ln "${collision_pdf}" "${tmp}/collision-output.svg" 2>/dev/null || cp "${collision_pdf}" "${tmp}/collision-output.svg"
compare_inspect_svg_collision "${collision_pdf}" "${tmp}/collision-output.svg"
rm -f "${tmp}/collision-output.svg"

while IFS='|' read -r label pdf password; do
    compare "${label}-object" flow-obj-dump pdfobj-dump "${root}/${pdf}" "${password}"
    compare "${label}-glyph" flow-glyph-dump pdfglyph-dump "${root}/${pdf}" "${password}"
    compare "${label}-token" flow-tsv-dump pdftokens-dump "${root}/${pdf}" "${password}"
    compare_inspect --backend-info "${root}/${pdf}" "${password}"
    compare_inspect --objects "${root}/${pdf}" "${password}"
    compare_inspect --glyphs "${root}/${pdf}" "${password}"
    compare_inspect_svg "${root}/${pdf}" "${password}"
done <<'ENCRYPTED'
v1r2-empty-no-password|fixtures/encrypted/v1r2-empty-password.pdf|
v1r2-empty|fixtures/encrypted/v1r2-empty-password.pdf|owner
v1r2-user|fixtures/encrypted/v1r2-user-password.pdf|user
v1r2-owner|fixtures/encrypted/v1r2-owner-password.pdf|owner
v5r5-user|fixtures/encrypted/v5r5-aes256.pdf|user
v5r5-owner|fixtures/encrypted/v5r5-aes256.pdf|owner
v5r6-user|fixtures/encrypted/v5r6-aes256.pdf|user
v5r6-owner|fixtures/encrypted/v5r6-aes256.pdf|owner
v1r2-wrong-password|fixtures/encrypted/v1r2-user-password.pdf|wrong
v5r5-wrong-password|fixtures/encrypted/v5r5-aes256.pdf|wrong
v5r6-wrong-password|fixtures/encrypted/v5r6-aes256.pdf|wrong
ENCRYPTED

while IFS='|' read -r label old_pdf new_pdf; do
    compare_pair "${label}" "${root}/${old_pdf}" "${root}/${new_pdf}"
done <<'PAIRS'
case1-japanese-typst|fixtures/external/case1-japanese-typst/old.pdf|fixtures/external/case1-japanese-typst/new.pdf
case2-japanese-typst|fixtures/external/case2-japanese-typst/old.pdf|fixtures/external/case2-japanese-typst/new.pdf
case3-typst|fixtures/external/case3-typst/old.pdf|fixtures/external/case3-typst/new.pdf
case4-case5-japanese-typst|fixtures/external/case4-case5-japanese-typst/old.pdf|fixtures/external/case4-case5-japanese-typst/new.pdf
japanese-typst|fixtures/external/japanese-typst/old.pdf|fixtures/external/japanese-typst/new.pdf
vertical-tectonic-moved|fixtures/external/vertical-tectonic/vertical-old.pdf|fixtures/external/vertical-tectonic/vertical-moved.pdf
vertical-tectonic-changed|fixtures/external/vertical-tectonic/vertical-old.pdf|fixtures/external/vertical-tectonic/vertical-changed.pdf
PAIRS

if [[ "${failures}" -ne 0 ]]; then
    echo "blood oracle comparisons failed: ${failures}/${comparisons}" >&2
    exit 1
fi

echo "blood oracle comparisons passed: ${comparisons}/${comparisons}"
