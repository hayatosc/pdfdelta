#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "${script_dir}/.." && pwd)"
rust_bin="${1:-${root}/target/debug/pdfbench}"
blood_bin="${2:-${script_dir}/pdfdelta}"
tmp="$(mktemp -d)"
trap 'rm -rf "${tmp}"' EXIT

failures=0
comparisons=0

compare() {
    local label="$1" rust_mode="$2" blood_mode="$3" pdf="$4"
    comparisons=$((comparisons + 1))
    set +e
    "${rust_bin}" "${rust_mode}" "${pdf}" >"${tmp}/rust.out" 2>"${tmp}/rust.err"
    rust_rc=$?
    "${blood_bin}" "${blood_mode}" "${pdf}" >"${tmp}/blood.out" 2>"${tmp}/blood.err"
    blood_rc=$?
    set -e
    if [[ "${rust_rc}" -ne "${blood_rc}" ]] || ! cmp -s "${tmp}/rust.out" "${tmp}/blood.out"; then
        echo "oracle mismatch: ${label} ${pdf} rust_rc=${rust_rc} blood_rc=${blood_rc}" >&2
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
done < <(find "${root}/fixtures/external" -mindepth 2 -maxdepth 2 -type f -name '*.pdf' -print0 | sort -z)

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
