#!/usr/bin/env bash
# Download the picamatl benchmark corpus and check every file against
# corpus.sha256, the hashes the README was measured with. A file that is
# already present and matches is not downloaded again. A download that
# differs (publishers revise documents) is kept as <name>.changed, never
# under the corpus name, and the script exits 1.

set -euo pipefail
cd "$(dirname "$0")/.."

mkdir -p corpus corpus-expanded
changed=0

matches() { # file path-in-manifest
    local want got
    want=$(awk -v f="$2" '$2 == f { print $1 }' corpus.sha256)
    if [ -z "$want" ]; then
        echo "corpus.sha256 has no entry for $2" >&2
        exit 1
    fi
    got=$(sha256sum "$1" | cut -d' ' -f1)
    [ "$got" = "$want" ]
}

fetch() { # url dest
    if [ -f "$2" ] && matches "$2" "$2"; then
        echo "ok (already here)  $2"
        return
    fi
    if ! curl -sSL --fail "$1" -o "$2.part"; then
        echo "DOWNLOAD FAILED    $2" >&2
        rm -f "$2.part"
        changed=$((changed + 1))
    elif matches "$2.part" "$2"; then
        mv "$2.part" "$2"
        echo "ok                 $2"
    else
        mv "$2.part" "$2.changed"
        echo "HASH MISMATCH      $2 (kept as $2.changed)" >&2
        changed=$((changed + 1))
    fi
}

# --- direct downloads ---

fetch "https://arxiv.org/pdf/1706.03762v3" corpus/arxiv-attention.pdf
fetch "https://arxiv.org/pdf/2006.11239" corpus-expanded/arxiv-diffusion.pdf
fetch "https://arxiv.org/pdf/2303.08774" corpus-expanded/arxiv-gpt4.pdf
fetch "https://www.irs.gov/pub/irs-pdf/i1040gi.pdf" corpus/irs-1040gi.pdf
fetch "https://www.irs.gov/pub/irs-prior/fw2--2026.pdf" corpus-expanded/irs-w2.pdf
fetch "https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-63b.pdf" corpus-expanded/nist-sp800-63b.pdf
fetch "https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf" corpus/nist-ssdf.pdf
fetch "https://www2.census.gov/library/publications/decennial/2020/census-briefs/c2020br-01.pdf" corpus-expanded/census-brief.pdf

# --- manual downloads (form portals / discussion attachments) ---

cat >&2 <<'EOF'

Two files need manual download (no stable direct URLs):

1. cmyk-jpeg.pdf       — CMYK JPEG sample circulated in the pdf.js/pypdf
                         test discussions. Place in corpus-expanded/.
2. xfa_filled_imm1344e.pdf — IRCC IMM 1344 filled form. Place in corpus-expanded/.
   (REDACT any personal data before re-sharing.)
3. xfa_issue14315.pdf  — from the pikepdf issue #14315 attachments.
4. pypdf-cmyk.pdf      — from the pypdf test assets.
5. wiki-pdf.pdf / wiki-cmyk-topic.pdf — print the Wikipedia articles
   ("Ada Lovelace", "Offset printing") to PDF.
6. adobe-spec.pdf      — the ISO 32000-1 reference ("PDF32000.book"),
   distributed with Adobe's SDK documentation; or substitute any large
   PDF-spec-derived document.
7. dummy.pdf           — generate with LibreOffice: create a blank document,
   export as PDF.

After placing each file, verify its hash:
  scripts/verify-corpus.sh
EOF

echo
if [ "$changed" -gt 0 ]; then
    echo "$changed download(s) failed or differ from corpus.sha256 (see above)."
    exit 1
fi
echo "Direct downloads complete, every hash matches corpus.sha256."
echo "For the manual files, run scripts/verify-corpus.sh after placing them."
