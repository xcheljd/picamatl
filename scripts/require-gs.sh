# Sourced by the benchmark scripts that compare against Ghostscript; not run on its own.
#
# The Ghostscript numbers in README.md were measured with one Ghostscript version, and they
# move between versions: going from 10.07.1 to 10.08.0 changed three cells with the same
# commands, two of them from a smaller file to one larger than the input. So these scripts
# stop when the installed Ghostscript is not the pinned version.
#
# To measure another version on purpose, name it:
#   PICAMATL_GS_VERSION=10.09.0 scripts/bench-full.sh
# and say which version produced any number you publish.

picamatl_gs_pinned="${PICAMATL_GS_VERSION:-10.08.0}"

if ! command -v gs >/dev/null 2>&1; then
  echo "error: Ghostscript (gs) is not on PATH; these benchmarks need version $picamatl_gs_pinned." >&2
  exit 1
fi

picamatl_gs_found="$(gs --version 2>/dev/null || true)"
if [ "$picamatl_gs_found" != "$picamatl_gs_pinned" ]; then
  echo "error: found Ghostscript ${picamatl_gs_found:-of unknown version}; these benchmarks are pinned to $picamatl_gs_pinned." >&2
  echo "       Ghostscript's output sizes change between versions, so numbers do not carry over." >&2
  echo "       To measure this version on purpose: PICAMATL_GS_VERSION=${picamatl_gs_found:-<version>} $0" >&2
  exit 1
fi
