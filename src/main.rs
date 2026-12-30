//! The `picamatl` CLI: a thin binary over [`picamatl::optimize_with_options`].
//!
//! Every optimization default is taken from [`OptimizeOptions::default()`] at
//! runtime — the CLI never hardcodes a tunable value that could drift from
//! the library. Flags map 1:1 to the `with_*` builder setters; boolean
//! options come as `--<flag>` / `--no-<flag>` pairs so either direction of a
//! future library-default flip stays expressible.
//!
//! One flag name differs from its setter, deliberately and only in spelling:
//! `--allow-lossy` / `--no-allow-lossy` drive
//! [`OptimizeOptions::allow_lossy_reencode`] (setter
//! `with_allow_lossy_reencode`). The library name says *what* is allowed; the
//! flag stays short because it is the consent gate users type most. Renaming
//! either side is a breaking change, so the mismatch is documented rather than
//! papered over — every other flag matches its setter name exactly.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use clap::Parser;
use picamatl::{DeflateBackend, OptimizeOptions, Preset, SignatureHandling, SignatureInfo};

/// How far into the file to look for `%PDF-`. The PDF spec's implementation
/// notes allow junk before the header; 1024 bytes is the tolerance most
/// readers apply.
const HEADER_SCAN_LIMIT: usize = 1024;

/// Rendered under `--help` so the boolean defaults are always the library's
/// current ones, never a doc string that could go stale.
fn defaults_blurb() -> String {
    fn on_off(v: bool) -> &'static str {
        if v {
            "on"
        } else {
            "off"
        }
    }
    let d = OptimizeOptions::default();
    format!(
        "Boolean defaults (from OptimizeOptions::default()):\n  \
         strip-accessibility {}, strip-metadata {},\n  \
         strip-private-data {},\n  \
         pack-object-streams {},\n  \
         downsample-flate-images {}, subset-fonts {},\n  \
         convert-type1 {}, strip-hinting {}, recompress-bitonal-images {},\n  \
         jbig2-bitonal-images {}, allow-lossy {}, collapse-gray-images {},\n  \
         flatten-forms {}",
        on_off(d.strip_accessibility),
        on_off(d.strip_metadata),
        on_off(d.strip_private_data),
        on_off(d.pack_object_streams),
        on_off(d.downsample_flate_images),
        on_off(d.subset_fonts),
        on_off(d.convert_type1),
        on_off(d.strip_hinting),
        on_off(d.recompress_bitonal_images),
        on_off(d.jbig2_bitonal_images),
        on_off(d.allow_lossy_reencode),
        on_off(d.collapse_gray_images),
        on_off(d.flatten_forms),
    )
}

/// `eprintln!` that ignores a closed or full stderr: a message nobody can
/// read must not stop a batch.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

#[derive(Parser)]
#[command(
    name = "picamatl",
    version,
    about = "PDF size optimizer: CTM-aware effective-DPI downsampling \
             with a hard fail-safe contract (never larger, never corrupt)",
    after_help = defaults_blurb(),
)]
struct Cli {
    /// Input PDF: one file, or a directory (every *.pdf directly inside it,
    /// non-recursive). Shell globs work unquoted the usual way; this tool does
    /// not expand patterns itself.
    #[arg(value_name = "INPUT")]
    input: PathBuf,

    /// Output path (single-file input only) [default: <input>.optimized.pdf]
    #[arg(short, long, value_name = "PATH", conflicts_with_all = ["output_dir", "suffix"])]
    output: Option<PathBuf>,

    /// With no --output, overwrite the input file in place (single-file input
    /// only)
    #[arg(long, conflicts_with_all = ["output_dir", "suffix"])]
    force: bool,

    /// Batch mode: write each output into this directory, same file name
    #[arg(long, value_name = "DIR")]
    output_dir: Option<PathBuf>,

    /// Batch/rename mode: append this suffix to the stem, e.g. --suffix
    /// "-small" turns report.pdf into report-small.pdf (written beside the
    /// input unless --output-dir is also given)
    #[arg(long, value_name = "SUFFIX", allow_hyphen_values = true)]
    suffix: Option<String>,

    /// Print one JSON object per input to stdout, each on its own line;
    /// messages for people still go to stderr
    #[arg(long)]
    json: bool,

    /// Give up on a file after about this many seconds and copy it unchanged;
    /// one image or step that has begun is still finished
    #[arg(long, value_name = "SECONDS", value_parser = parse_seconds)]
    time_limit: Option<std::time::Duration>,

    /// Start from the options for one purpose. Options you give yourself still
    /// win. Without a preset, files suit reading on a screen
    #[arg(long, value_enum, value_name = "PRESET")]
    preset: Option<PresetArg>,

    #[arg(long, value_name = "DPI", help = with_default(
        "Target resolution (DPI) for over-resolution images; <= 0 disables downsampling",
        OptimizeOptions::default().target_dpi))]
    target_dpi: Option<f32>,

    #[arg(long, value_name = "Q", help = with_default(
        "JPEG quality (1-100) for re-encoded images",
        OptimizeOptions::default().jpeg_quality),
          value_parser = clap::value_parser!(u8).range(1..=100))]
    jpeg_quality: Option<u8>,

    #[arg(long, value_name = "FACTOR", help = with_default(
        "Only downsample when effective DPI exceeds target-dpi by this factor (minimum 1.0)",
        OptimizeOptions::default().dpi_margin))]
    dpi_margin: Option<f32>,

    #[arg(long, value_name = "DPI", help = with_default(
        "Higher target DPI for chart/diagram images with rendered text; only acts above a \
         positive --target-dpi; 0 disables",
        OptimizeOptions::default().figure_dpi.unwrap_or(0.0)))]
    figure_dpi: Option<f32>,

    #[arg(long, value_name = "DPI", help = with_default(
        "Higher target DPI for scanned pages of text; only acts above a positive \
         --target-dpi; 0 disables",
        OptimizeOptions::default().text_dpi.unwrap_or(0.0)))]
    text_dpi: Option<f32>,

    /// Strip the accessibility structure tree (accessibility-lossy)
    #[arg(long, overrides_with = "no_strip_accessibility")]
    strip_accessibility: bool,
    /// Keep the accessibility structure tree
    #[arg(long)]
    no_strip_accessibility: bool,

    /// Strip every /Metadata (XMP) packet; breaks PDF/A and PDF/UA
    /// identification
    #[arg(long, overrides_with = "no_strip_metadata")]
    strip_metadata: bool,
    /// Keep /Metadata (XMP) packets
    #[arg(long)]
    no_strip_metadata: bool,

    /// Strip every /PieceInfo (private authoring-application data); costs
    /// round-trip editability in the producing application
    #[arg(long, overrides_with = "no_strip_private_data")]
    strip_private_data: bool,
    /// Keep /PieceInfo private application data
    #[arg(long)]
    no_strip_private_data: bool,

    /// Pack eligible objects into PDF 1.5 object streams
    #[arg(long, overrides_with = "no_pack_object_streams")]
    pack_object_streams: bool,
    /// Do not pack objects into PDF 1.5 object streams
    #[arg(long)]
    no_pack_object_streams: bool,

    /// Downsample over-resolution FlateDecode raster images in place
    #[arg(long, overrides_with = "no_downsample_flate_images")]
    downsample_flate_images: bool,
    /// Leave FlateDecode raster images untouched
    #[arg(long)]
    no_downsample_flate_images: bool,

    /// Subset embedded fonts (Type0/CIDFontType2 Identity-H/V and simple
    /// TrueType)
    #[arg(long, overrides_with = "no_subset_fonts")]
    subset_fonts: bool,
    /// Do not subset embedded fonts
    #[arg(long)]
    no_subset_fonts: bool,

    /// Convert embedded Type1 fonts to subsetted Type1C (CFF), swapping
    /// each font only when strictly smaller
    #[arg(long, overrides_with = "no_convert_type1")]
    convert_type1: bool,
    /// Leave embedded Type1 fonts untouched
    #[arg(long)]
    no_convert_type1: bool,

    /// Strip hinting: TrueType instructions from subsetted fonts, and Type2
    /// hints from every Type1C (CFF) program (rasterization-lossy at small
    /// sizes; strictly opt-in)
    #[arg(long, overrides_with = "no_strip_hinting")]
    strip_hinting: bool,
    /// Keep TrueType and Type1C hinting
    #[arg(long)]
    no_strip_hinting: bool,

    /// Losslessly recompress bitonal (1-bit) images to CCITT G4
    #[arg(long, overrides_with = "no_recompress_bitonal_images")]
    recompress_bitonal_images: bool,
    /// Do not recompress bitonal images
    #[arg(long)]
    no_recompress_bitonal_images: bool,

    /// Losslessly re-store CCITT bitonal images as JBIG2 when smaller
    #[arg(long, overrides_with = "no_jbig2_bitonal_images")]
    jbig2_bitonal_images: bool,
    /// Keep CCITT bitonal images as stored (no JBIG2 re-encoding)
    #[arg(long)]
    no_jbig2_bitonal_images: bool,

    /// Allow LOSSY re-encoding of lossless FlateDecode images to JPEG
    /// (encoding-class change; strictly opt-in)
    #[arg(long = "allow-lossy", overrides_with = "no_allow_lossy")]
    allow_lossy: bool,
    /// Never re-encode lossless images to JPEG
    #[arg(long = "no-allow-lossy")]
    no_allow_lossy: bool,

    /// Losslessly collapse channel-identical DeviceRGB Flate images to
    /// DeviceGray (rewrites /ColorSpace; strictly opt-in)
    #[arg(long, overrides_with = "no_collapse_gray_images")]
    collapse_gray_images: bool,
    /// Do not collapse channel-identical RGB images to grayscale
    #[arg(long)]
    no_collapse_gray_images: bool,

    /// Flatten interactive forms: paint widget appearances into the page and
    /// remove /AcroForm, the field tree, XFA and every widget annotation.
    /// Declines any document where a field value could not be preserved
    /// (semantic change; strictly opt-in)
    #[arg(long, overrides_with = "no_flatten_forms")]
    flatten_forms: bool,
    /// Leave interactive forms untouched
    #[arg(long)]
    no_flatten_forms: bool,

    /// Deflate backend for the final re-deflate and xref-stream passes:
    /// zopfli is ~30x the CPU for a few percent smaller output
    #[arg(long, value_enum, value_name = "BACKEND")]
    deflate_backend: Option<DeflateBackendArg>,

    /// What to do when the input carries a digital signature. Optimization
    /// re-serializes the document, invalidating /ByteRange digests. warn
    /// (default) prints one stderr line and proceeds; silence proceeds
    /// without the warning
    #[arg(long, value_enum, value_name = "MODE")]
    on_signature: Option<SignatureHandlingArg>,
}

/// Help text that names the library's default. The option itself stays `None`
/// when absent, so that a preset can tell.
fn with_default(help: &str, default: impl std::fmt::Display) -> String {
    format!("{help} [default: {default}]")
}

/// CLI mirror of [`picamatl::Preset`] so the library type stays free of clap
/// derives.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum PresetArg {
    /// Smallest files; photos look softer, some graphics become JPEGs
    Email,
    /// Sharper photos, larger files
    Print,
    /// Image resolution and quality untouched, largest files
    FullQuality,
}

impl From<PresetArg> for Preset {
    fn from(arg: PresetArg) -> Self {
        match arg {
            PresetArg::Email => Preset::Email,
            PresetArg::Print => Preset::Print,
            PresetArg::FullQuality => Preset::FullQuality,
        }
    }
}

/// CLI mirror of [`picamatl::SignatureHandling`] so the library type stays
/// free of clap derives. `None` (flag absent) keeps the library default.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum SignatureHandlingArg {
    Warn,
    Silence,
}

impl From<SignatureHandlingArg> for SignatureHandling {
    fn from(arg: SignatureHandlingArg) -> Self {
        match arg {
            SignatureHandlingArg::Warn => SignatureHandling::Warn,
            SignatureHandlingArg::Silence => SignatureHandling::Silence,
        }
    }
}

/// CLI mirror of [`picamatl::DeflateBackend`] so the library type stays free of
/// clap derives. `None` (flag absent) keeps the library default.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum DeflateBackendArg {
    Zlib,
    Zopfli,
}

impl From<DeflateBackendArg> for DeflateBackend {
    fn from(arg: DeflateBackendArg) -> Self {
        match arg {
            DeflateBackendArg::Zlib => DeflateBackend::Zlib,
            DeflateBackendArg::Zopfli => DeflateBackend::Zopfli,
        }
    }
}

/// Fold a `--<flag>` / `--no-<flag>` pair down to one value. The pair
/// mutually overrides in clap (last occurrence wins), so at most one of
/// `yes` / `no` is set; when neither is, `default` stands: the preset's value
/// or the library's.
fn resolve(yes: bool, no: bool, default: bool) -> bool {
    match (yes, no) {
        (true, _) => true,
        (_, true) => false,
        (false, false) => default,
    }
}

fn parse_seconds(text: &str) -> Result<std::time::Duration, String> {
    let seconds: f64 = text.parse().map_err(|_| "not a number".to_string())?;
    if seconds <= 0.0 {
        return Err("must be more than 0".to_string());
    }
    std::time::Duration::try_from_secs_f64(seconds).map_err(|e| e.to_string())
}

fn options_from(cli: &Cli) -> OptimizeOptions {
    let d = match cli.preset {
        Some(preset) => OptimizeOptions::preset(preset.into()),
        None => OptimizeOptions::default(),
    };
    d.with_time_limit(cli.time_limit)
        .with_target_dpi(cli.target_dpi.unwrap_or(d.target_dpi))
        .with_jpeg_quality(cli.jpeg_quality.unwrap_or(d.jpeg_quality))
        .with_dpi_margin(cli.dpi_margin.unwrap_or(d.dpi_margin))
        .with_figure_dpi(cli.figure_dpi.or(d.figure_dpi).unwrap_or(0.0))
        .with_text_dpi(cli.text_dpi.or(d.text_dpi).unwrap_or(0.0))
        .with_strip_accessibility(resolve(
            cli.strip_accessibility,
            cli.no_strip_accessibility,
            d.strip_accessibility,
        ))
        .with_strip_metadata(resolve(
            cli.strip_metadata,
            cli.no_strip_metadata,
            d.strip_metadata,
        ))
        .with_strip_private_data(resolve(
            cli.strip_private_data,
            cli.no_strip_private_data,
            d.strip_private_data,
        ))
        .with_pack_object_streams(resolve(
            cli.pack_object_streams,
            cli.no_pack_object_streams,
            d.pack_object_streams,
        ))
        .with_downsample_flate_images(resolve(
            cli.downsample_flate_images,
            cli.no_downsample_flate_images,
            d.downsample_flate_images,
        ))
        .with_subset_fonts(resolve(
            cli.subset_fonts,
            cli.no_subset_fonts,
            d.subset_fonts,
        ))
        .with_convert_type1(resolve(
            cli.convert_type1,
            cli.no_convert_type1,
            d.convert_type1,
        ))
        .with_strip_hinting(resolve(
            cli.strip_hinting,
            cli.no_strip_hinting,
            d.strip_hinting,
        ))
        .with_recompress_bitonal_images(resolve(
            cli.recompress_bitonal_images,
            cli.no_recompress_bitonal_images,
            d.recompress_bitonal_images,
        ))
        .with_jbig2_bitonal_images(resolve(
            cli.jbig2_bitonal_images,
            cli.no_jbig2_bitonal_images,
            d.jbig2_bitonal_images,
        ))
        .with_allow_lossy_reencode(resolve(
            cli.allow_lossy,
            cli.no_allow_lossy,
            d.allow_lossy_reencode,
        ))
        .with_collapse_gray_images(resolve(
            cli.collapse_gray_images,
            cli.no_collapse_gray_images,
            d.collapse_gray_images,
        ))
        .with_flatten_forms(resolve(
            cli.flatten_forms,
            cli.no_flatten_forms,
            d.flatten_forms,
        ))
        .with_deflate_backend(
            cli.deflate_backend
                .map(DeflateBackend::from)
                .unwrap_or(d.deflate_backend),
        )
        .with_on_signature(
            cli.on_signature
                .map(SignatureHandling::from)
                .unwrap_or(d.on_signature),
        )
}

/// Write `bytes` to `path` through a sibling temporary file that is renamed
/// over the target once fully written and synced. With `--force` the target
/// IS the input: a plain truncate-then-write would leave the user's only
/// copy empty after a crash, a full disk or a kill mid-write, so the input
/// stays intact until the complete output exists next to it. `rename` is
/// atomic on the same filesystem, which a sibling path guarantees.
///
/// Replacing a file keeps what `rename` would lose: a symlink still points at
/// the (rewritten) file, and the file keeps its permissions.
fn write_atomically(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let existing = std::fs::metadata(path).ok();
    if existing.as_ref().is_some_and(|m| !m.is_file()) {
        // A pipe or a device: written to, not replaced.
        return std::fs::write(path, bytes);
    }
    let target = match existing {
        Some(_) => std::fs::canonicalize(path)?,
        None => path.to_path_buf(),
    };
    let (tmp, mut file) = create_temporary(&target, existing.is_some())?;
    let result = (|| {
        file.write_all(bytes)?;
        if let Some(meta) = &existing {
            file.set_permissions(meta.permissions())?;
        }
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, &target)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// A new file next to `target`, under a name nobody could have prepared:
/// `create_new` refuses anything already there, a symlink included. With
/// `private`, only the owner can read it until its permissions are set.
fn create_temporary(
    target: &std::path::Path,
    private: bool,
) -> std::io::Result<(PathBuf, std::fs::File)> {
    use std::hash::{BuildHasher, Hasher};
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut attempts = 0;
    loop {
        // The standard library's per-process random hash keys.
        let random = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        let tmp = target.with_file_name(format!(".{random:016x}.picamatl-tmp"));
        match options.open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempts < 16 => {
                attempts += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Expand the input argument into the list of PDFs to process. A directory
/// yields its non-recursive *.pdf entries (sorted); a literal path is used
/// as-is even if it does not exist yet (the read error will name it).
fn collect_inputs(input: &std::path::Path) -> Vec<PathBuf> {
    if input.is_dir() {
        let mut pdfs: Vec<PathBuf> = std::fs::read_dir(input)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
            })
            .collect();
        pdfs.sort();
        return pdfs;
    }
    vec![input.to_path_buf()]
}

/// Resolve one input's output path under the flag combination. The
/// single-file `-o`/`--force` forms keep their historical meaning; the batch
/// forms (--output-dir / --suffix) compute `<dir?>/<stem><suffix>.pdf`.
fn resolve_output(input: &std::path::Path, cli: &Cli) -> Result<(PathBuf, bool), String> {
    if let Some(dir) = &cli.output_dir {
        let stem = input
            .file_stem()
            .ok_or_else(|| format!("{} has no file name", input.display()))?;
        let suffix = cli.suffix.as_deref().unwrap_or("");
        let mut name = stem.to_os_string();
        name.push(suffix);
        name.push(".pdf");
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        return Ok((dir.join(name), false));
    }
    if let Some(suffix) = &cli.suffix {
        let stem = input
            .file_stem()
            .ok_or_else(|| format!("{} has no file name", input.display()))?;
        let mut name = stem.to_os_string();
        name.push(suffix.as_str());
        name.push(".pdf");
        let parent = input.parent().unwrap_or(std::path::Path::new("."));
        return Ok((parent.join(name), false));
    }
    match (&cli.output, cli.force) {
        (Some(path), _) => Ok((path.clone(), false)),
        (None, true) => Ok((input.to_path_buf(), false)),
        (None, false) => Ok((input.with_extension("optimized.pdf"), true)),
    }
}

/// The signature warning line. Built here rather than in the library, which
/// performs no I/O and owns no user-facing copy; split out of `optimize_one`
/// so `signature_warning_agrees_with_itself` can pin the singular/plural
/// agreement, which a stray line continuation has broken before.
fn signature_warning(signatures: &[SignatureInfo]) -> String {
    let named: Vec<String> = signatures.iter().map(ToString::to_string).collect();
    let (plural, verb) = if signatures.len() == 1 {
        ("", "is")
    } else {
        ("s", "are")
    };
    format!(
        "warning: {} digital signature{plural} detected — optimization \
         re-serializes the document, so the /ByteRange digest{plural} {verb} \
         invalidated in the output: {}. Proceeding; pass \
         --on-signature silence to suppress this warning.",
        signatures.len(),
        named.join("; ")
    )
}

/// One file under every spelling of its path. For a file that does not exist
/// yet, its real directory and its name.
fn same_place(path: &std::path::Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    let parent = match path.parent() {
        Some(parent) if parent != std::path::Path::new("") => parent,
        _ => std::path::Path::new("."),
    };
    match (std::fs::canonicalize(parent), path.file_name()) {
        (Ok(parent), Some(name)) => parent.join(name),
        _ => path.to_path_buf(),
    }
}

/// The files a run must not write to: every input, and what it has already
/// written.
struct Taken {
    inputs: Vec<PathBuf>,
    outputs: Vec<PathBuf>,
}

impl Taken {
    /// Claim `output` for `input`, or say why it cannot be written.
    fn claim(
        &mut self,
        input: &std::path::Path,
        output: &std::path::Path,
        force: bool,
    ) -> Result<(), String> {
        let place = same_place(output);
        let shown = output.display();
        if place == same_place(input) {
            if !force {
                return Err(format!("refusing to overwrite {shown} without --force"));
            }
        } else if self.inputs.contains(&place) {
            return Err(format!(
                "not writing {}: its output {shown} is another input",
                input.display()
            ));
        } else if self.outputs.contains(&place) {
            return Err(format!(
                "not writing {}: {shown} already holds the output of another input",
                input.display()
            ));
        }
        self.outputs.push(place);
        Ok(())
    }
}

/// `text` as a JSON string.
fn json_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            // U+2028 and U+2029 are legal, but end a line in some readers.
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => {
                out.push_str(&format!("\\u{:04x}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The `--json` line for a file that was written.
fn json_result(
    input: &std::path::Path,
    output: &std::path::Path,
    (input_bytes, output_bytes): (usize, usize),
    seconds: f64,
    report: &picamatl::OptimizeReport,
) -> String {
    let status = if report.rewritten {
        "optimized"
    } else {
        "unchanged"
    };
    let reason = match report.unchanged {
        Some(reason) => json_string(reason.as_str()),
        None => "null".to_string(),
    };
    let signatures: Vec<String> = report
        .signatures
        .iter()
        .map(|signature| {
            let object = match signature.object {
                Some((number, generation)) => format!("[{number},{generation}]"),
                None => "null".to_string(),
            };
            let kind = json_string(signature.kind.label());
            format!("{{\"kind\":{kind},\"object\":{object}}}")
        })
        .collect();
    format!(
        "{{\"input\":{},\"status\":\"{status}\",\"reason\":{reason},\"output\":{},\
         \"input_bytes\":{input_bytes},\"output_bytes\":{output_bytes},\
         \"seconds\":{seconds:.3},\"broken_signatures\":[{}]}}",
        json_string(&input.to_string_lossy()),
        json_string(&output.to_string_lossy()),
        signatures.join(",")
    )
}

/// The `--json` line for a file that failed.
fn json_error(input: &std::path::Path, message: &str) -> String {
    format!(
        "{{\"input\":{},\"status\":\"error\",\"error\":{}}}",
        json_string(&input.to_string_lossy()),
        json_string(message)
    )
}

/// Optimize one file and return its `--json` line.
fn optimize_one(input: &std::path::Path, cli: &Cli, taken: &mut Taken) -> Result<String, String> {
    let shown_in = input.display();
    let bytes = std::fs::read(input).map_err(|e| format!("cannot read {shown_in}: {e}"))?;

    let head = &bytes[..bytes.len().min(HEADER_SCAN_LIMIT)];
    if !head.windows(b"%PDF-".len()).any(|w| w == b"%PDF-") {
        return Err(format!(
            "{shown_in} is not a PDF (no %PDF- header in the first 1 KiB)"
        ));
    }

    let (output_path, defaulted) = resolve_output(input, cli)?;
    taken.claim(input, &output_path, cli.force)?;
    let shown_out = output_path.display();
    if defaulted {
        say!(
            "no --output given: writing to {shown_out} \
             (use -o to choose a path, --output-dir/--suffix for batches, \
             or --force to overwrite the input)"
        );
    }

    // The library is infallible by contract: on any internal error or panic it
    // returns the input bytes unchanged, so the only failures the CLI can see
    // are I/O.
    let started = Instant::now();
    let (optimized, report) = picamatl::optimize_with_report(&bytes, options_from(cli));
    let secs = started.elapsed().as_secs_f64();

    // Signatures are reported only for a run that actually returned a
    // rewritten document, so this line can never contradict the
    // "wrote a byte-for-byte copy" note below it. `rewritten` is checked
    // anyway: the honesty of this warning is the whole feature.
    if report.rewritten && !report.signatures.is_empty() {
        say!("{}", signature_warning(&report.signatures));
    }

    write_atomically(&output_path, &optimized)
        .map_err(|e| format!("cannot write {shown_out}: {e}"))?;

    let (in_len, out_len) = (bytes.len(), optimized.len());
    let saved = 100.0 * (1.0 - out_len as f64 / in_len as f64);
    say!(
        "{shown_in}: {in_len} bytes -> {out_len} bytes \
         ({saved:.1}% saved) in {secs:.2}s -> {shown_out}"
    );
    if let Some(reason) = report.unchanged {
        say!("note: {reason}; wrote a byte-for-byte copy");
        if cli.strip_metadata || cli.strip_private_data || cli.strip_accessibility {
            say!("note: the copy still holds everything the --strip options would remove");
        }
    }
    Ok(json_result(
        input,
        &output_path,
        (in_len, out_len),
        secs,
        &report,
    ))
}

fn run(cli: &Cli) -> Result<(), RunError> {
    let inputs = collect_inputs(&cli.input);
    if inputs.is_empty() {
        return Err(format!("no *.pdf files found in {}", cli.input.display()).into());
    }
    let multiple = inputs.len() > 1;
    if multiple && (cli.output.is_some() || cli.force) {
        // Spell the separator on the near side of the `\`: a line continuation
        // eats the newline AND the next line's indent, which is exactly how
        // this string shipped with 14 literal spaces in it.
        return Err("--output/--force apply to a single input; for multiple \
                    files use --output-dir and/or --suffix"
            .to_string()
            .into());
    }
    let mut failed = 0usize;
    let mut taken = Taken {
        inputs: inputs.iter().map(|input| same_place(input)).collect(),
        outputs: Vec::new(),
    };
    for input in &inputs {
        // Batch semantics: one bad file must not lose the rest. The failure
        // count still turns the overall exit code nonzero.
        let result = optimize_one(input, cli, &mut taken);
        if let Err(message) = &result {
            failed += 1;
            say!("error: {message}");
        }
        if cli.json {
            use std::io::Write;
            let line = result.unwrap_or_else(|message| json_error(input, &message));
            // Unlike stderr, this is what the caller asked for. Stop: nobody
            // would learn about the files that follow.
            if let Err(e) = writeln!(std::io::stdout(), "{line}") {
                return Err(format!("cannot write to stdout: {e}").into());
            }
        }
    }
    if failed > 0 {
        // The per-file `error:` above already said everything there is to say
        // about a single input, so a summary would just repeat it in vaguer
        // words. Report the count only when it summarizes more than one file,
        // and use `Failed` so main() does not print a second `error:` line.
        return if inputs.len() == 1 {
            Err(RunError::Failed)
        } else {
            let total = inputs.len();
            Err(RunError::Message(format!(
                "{failed} of {total} inputs failed"
            )))
        };
    }
    Ok(())
}

/// A `run` failure that has already been reported ([`RunError::Failed`]) or
/// still needs printing ([`RunError::Message`]). Keeping the distinction here
/// rather than in `main` is what stops a single bad file from producing two
/// `error:` lines, the second of them content-free.
enum RunError {
    Message(String),
    Failed,
}

impl From<String> for RunError {
    fn from(message: String) -> Self {
        RunError::Message(message)
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(RunError::Message(message)) => {
            say!("error: {message}");
            ExitCode::FAILURE
        }
        Err(RunError::Failed) => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(args: &[&str]) -> OptimizeOptions {
        let name_and_input = ["picamatl", "in.pdf"];
        options_from(&Cli::parse_from(name_and_input.iter().chain(args)))
    }

    #[test]
    fn no_flags_means_the_library_defaults() {
        let want = format!("{:?}", OptimizeOptions::default());
        assert_eq!(format!("{:?}", options(&[])), want);
    }

    #[test]
    fn presets_match_the_library_and_explicit_options_win() {
        for (name, preset) in [
            ("email", Preset::Email),
            ("print", Preset::Print),
            ("full-quality", Preset::FullQuality),
        ] {
            let want = format!("{:?}", OptimizeOptions::preset(preset));
            assert_eq!(format!("{:?}", options(&["--preset", name])), want);
        }
        // Even an option that repeats the library default, and in any order.
        let mixed = options(&[
            "--jpeg-quality",
            "78",
            "--no-allow-lossy",
            "--preset",
            "email",
            "--figure-dpi",
            "0",
            "--text-dpi",
            "0",
        ]);
        assert_eq!(mixed.jpeg_quality, 78);
        assert!(!mixed.allow_lossy_reencode);
        assert_eq!(mixed.figure_dpi, None);
        assert_eq!(mixed.text_dpi, None);
        assert_eq!(mixed.target_dpi, 110.0);
        assert!(mixed.strip_private_data);
    }
    use picamatl::SignatureKind;

    fn info(object: Option<(u32, u16)>, kind: SignatureKind) -> SignatureInfo {
        SignatureInfo::new(object, kind)
    }

    #[test]
    fn signature_warning_agrees_with_itself() {
        // Singular is the common case, and the one a `\` line continuation
        // silently broke: it eats the newline AND the next line's indent, so
        // a separator has to be spelled out on the near side.
        let one = signature_warning(&[info(Some((7, 0)), SignatureKind::Field)]);
        assert!(
            one.contains("1 digital signature detected"),
            "singular count: {one}"
        );
        assert!(
            one.contains("the /ByteRange digest is invalidated"),
            "singular grammar (note the spaces): {one}"
        );
        assert!(
            one.contains("signature field (object 7 0)"),
            "naming: {one}"
        );

        let two = signature_warning(&[
            info(Some((7, 0)), SignatureKind::Field),
            info(None, SignatureKind::Permissions),
        ]);
        assert!(
            two.contains("2 digital signatures detected"),
            "plural count: {two}"
        );
        assert!(
            two.contains("the /ByteRange digests are invalidated"),
            "plural grammar: {two}"
        );
        assert!(
            two.contains(
                "signature field (object 7 0); \
                 permissions/usage-rights entry (direct dict, no object number)"
            ),
            "both findings named, semicolon-separated: {two}"
        );
    }

    #[test]
    fn signature_warning_names_the_suppression_flag() {
        // The warning has to tell the user how to turn it off, or `Silence`
        // is undiscoverable outside --help.
        let line = signature_warning(&[info(Some((3, 1)), SignatureKind::Dictionary)]);
        assert!(line.contains("--on-signature silence"), "{line}");
        assert!(
            line.contains("signature dictionary (object 3 1)"),
            "generation number must survive: {line}"
        );
    }
}
