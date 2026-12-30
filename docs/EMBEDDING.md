# Using picamatl in a service

For anyone calling picamatl from their own program, above all on files they do
not control. The measurements are from 0.4.8 on a 16-core Linux desktop in
normal use. `examples/embed.rs` is a small program to repeat them with.

## The call

```rust
use picamatl::{optimize_with_report, OptimizeOptions};

let pdf: &[u8] = include_bytes!("../fixtures/sample.pdf"); // any bytes
let (out, report) = optimize_with_report(pdf, OptimizeOptions::default());

assert!(out.len() <= pdf.len());
if report.rewritten {
    // `out` is a new, strictly smaller document. Store it.
} else {
    // `out` is your input, byte for byte. Keep what you had.
}
for signature in &report.signatures {
    // Rewriting broke this signature.
    println!("{signature}");
}
```

The call is synchronous and does no file or network I/O. `optimize` and
`optimize_with_options` return the same bytes without the report.

## There is no error to handle

The functions return bytes, not a `Result`. Whatever goes wrong, you get your
input back and `report.rewritten` is false. `report.unchanged` then says why:

| `UnchangedReason` | `as_str()` | Meaning |
|---|---|---|
| `NothingToGain` | `nothing-to-gain` | read, and nothing your options allow makes it smaller |
| `Unreadable` | `unreadable` | not a PDF, or too damaged to read at all |
| `Encrypted` | `encrypted` | needs a password, or its encryption cannot be kept exactly |
| `Damaged` | `damaged` | parts are missing or ambiguous; a rewrite could lose something |
| `OverLimits` | `over-limits` | would take too much memory or time |
| `TimedOut` | `timed-out` | your `time_limit` ran out |
| `InternalError` | `internal-error` | a bug in picamatl or a library it uses; please report it |

- The reason is the first obstacle met. New ones may be added, so handle
  unknown values.
- picamatl is not a validator. `NothingToGain` does not mean the file is sound,
  and a viewer may well open a `Damaged` one.
- Files encrypted with an empty user password are optimized and stay
  encrypted the same way.

**Digital signatures.** Rewriting a signed PDF always breaks its signature.
If signed files matter to you, keep the original whenever
`report.signatures` is not empty:

```rust
use picamatl::{optimize_with_report, OptimizeOptions};

fn shrink_unless_signed(pdf: Vec<u8>) -> Vec<u8> {
    let (out, report) = optimize_with_report(&pdf, OptimizeOptions::default());
    if report.signatures.is_empty() { out } else { pdf }
}
```

## What the fail-safe cannot catch

A panic inside picamatl is caught and becomes "input returned unchanged".
Three things are not:

| Event | Effect | What to do |
|---|---|---|
| Your build sets `panic = "abort"` | any panic ends your process | keep the default `unwind` |
| The system refuses memory | Rust aborts the process | leave headroom, or use a separate process |
| A crash inside mozjpeg, the bundled C library | ends the process | use a separate process |

picamatl prices streams before decoding them, so that a small file cannot ask
for gigabytes, and is fuzzed for this. Bugs of this kind have been found and
fixed, most recently in 0.4.10. If a crash would hurt, do not rely on that
alone: [run it in its own process](#a-separate-process).

A caught panic still goes through Rust's panic hook, which by default prints a
message to stderr.

## Memory

Your input stays in memory for the whole call, and the result is a second
buffer. Peak memory of the example program, everything included:

| File | Size | 1 thread | 4 threads | 16 threads |
|---|---:|---:|---:|---:|
| Adobe PDF 1.7 specification | 22.5 MB | 619 MB | 583 MB | 600 MB |
| NASA report, many images | 16.8 MB | 71 MB | 143 MB | 292 MB |
| IRS 1040 instructions | 4.4 MB | 198 MB | 200 MB | 200 MB |
| "Attention Is All You Need" | 2.2 MB | 88 MB | 115 MB | 152 MB |

File size is a poor guide. Files with many objects, like the specification,
cost the most, and threads add to files with many images. The worst crafted
file we know of peaks at about 900 MB. That is the worst found, not a
guaranteed ceiling.

**Calls add up.** The specification twice at once took 1.2 GB, and four times
2.3 GB. Cap how many run at the same time.

## Threads

picamatl works on images in parallel with [rayon], by default on the global
pool, which takes every core. In a service, give it a pool of its own:

```rust
use picamatl::{optimize_with_report, OptimizeOptions};

let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap();

let pdf: &[u8] = include_bytes!("../fixtures/sample.pdf");
let (out, report) =
    pool.install(|| optimize_with_report(pdf, OptimizeOptions::default()));
```

- **Only image-heavy files gain from threads.** The NASA report went from
  10.3 s on one thread to 3.5 s on four and 1.6 s on sixteen. The other three
  files gained little.
- **The pool does not limit calls.** A pool thread that waits inside one call
  may start another, so more calls than threads can be in memory. Count them
  yourself, as the semaphore below does.
- **Bytes do not depend on threads.** All five files we tried came out
  identical in size at 1, 2, 4 and 16 threads. Files encrypted with AES
  differ from run to run by a few bytes, because AES needs random values;
  nothing else depends on randomness, the clock or the environment.
- **Ordinary stacks are enough.** 2,215 PDFs, most of them damaged or crafted,
  ran without a stack overflow on rayon's default 2 MiB threads.

## Async servers

The call blocks for as long as the file takes, so keep it off the async
threads. With tokio, `spawn_blocking` does that and a semaphore caps the
memory:

```rust,ignore
struct Optimizer {
    pool: Arc<rayon::ThreadPool>,
    slots: Arc<tokio::sync::Semaphore>, // Semaphore::new(2): two at a time
}

impl Optimizer {
    async fn run(&self, pdf: Vec<u8>) -> (Vec<u8>, OptimizeReport) {
        let slot = self.slots.clone().acquire_owned().await.expect("never closed");
        let pool = Arc::clone(&self.pool);
        tokio::task::spawn_blocking(move || {
            let _slot = slot; // held until the work ends, even if the caller goes away
            pool.install(|| optimize_with_report(&pdf, OptimizeOptions::default()))
        })
        .await
        .expect("picamatl does not panic")
    }
}
```

Six requests for the specification with two slots peaked at 1.3 GB.

## Time limits

By default nothing limits the time a call takes. Typical files take from
milliseconds to a few seconds; a file with a hundred very large images took
15. `with_time_limit` gives up and returns the input:

```rust
use picamatl::{optimize_with_report, OptimizeOptions};
use std::time::Duration;

let options = OptimizeOptions::default().with_time_limit(Some(Duration::from_secs(20)));
let pdf: &[u8] = include_bytes!("../fixtures/sample.pdf");
let (out, report) = optimize_with_report(pdf, options);
```

picamatl looks at the clock between steps and before each image, and finishes
a step it has begun. So a call can run over the limit by the length of one
step: usually milliseconds, seconds for a very large image or document. A
running call cannot be cancelled from outside; dropping the future above stops
you waiting, not the work. For a hard limit, use a separate process and kill
it.

## A separate process

The strongest setup for files from strangers, because the operating system
then enforces memory and time. The command-line tool is enough:

```sh
( ulimit -v 4000000          # at most 4 GB of address space
  timeout 60 picamatl in.pdf -o out.pdf )
```

| Exit code | Meaning |
|---|---|
| 0 | `out.pdf` was written, smaller or as an exact copy |
| 1 | not a PDF, or a file could not be read or written |
| 2 | wrong options |
| 124 | `timeout` stopped it |
| 134 | it ran out of memory and aborted |

With `--json`, the tool also prints one JSON object per file to stdout, with the
sizes and the reason a file was left alone; the README describes the fields.

Treat every code but 0 as "keep the original". The output appears only when
it is complete. Killed in the middle of writing it, picamatl leaves a hidden
`.<random>.picamatl-tmp` file beside it, which you can delete.

## Options

Defaults may resample images stored at a higher resolution than the page shows,
and re-encode JPEGs at quality 78. Text, vectors, tags, metadata and forms are
kept. `OptimizeOptions::preset` starts from a set for one purpose instead
(`Preset::Email`, `Print` or `FullQuality`). Options worth knowing in a service:

| To | Set |
|---|---|
| leave every image's pixels alone | `with_target_dpi(0.0)` |
| keep images sharper | a higher `with_target_dpi`; `with_figure_dpi` for charts (195 by default); `with_text_dpi` for scanned pages of text (150) |
| support readers older than PDF 1.5 | `with_pack_object_streams(false)` |
| support readers without JBIG2 | `with_jbig2_bitonal_images(false)` |

Every other option is off by default because it gives something up. The
[API documentation](https://docs.rs/picamatl/latest/picamatl/struct.OptimizeOptions.html)
says what.

Whatever the options, a linearized file ("fast web view") that is rewritten
loses that layout.

## Versions

- picamatl is before 1.0. Under Cargo's rules a 0.4.x update will not break
  your build; 0.5 may.
- `OptimizeOptions` and `OptimizeReport` are `#[non_exhaustive]`: start from
  `OptimizeOptions::default()` and use the `with_` methods, and new options
  can arrive without breaking you.
- No type of a dependency is part of the API.
- **Output bytes can change in any release.** Do not compare them across
  versions, and pin the exact version if you need the same bytes again.

## Building and shipping

- Rust 1.88 or later, a C compiler, and NASM (for mozjpeg). Nothing extra is
  needed at run time.
- The test suite runs on Linux. macOS and Windows builds are made for every
  release, but the tests do not run there yet.
- picamatl is MIT or Apache-2.0, and all its dependencies are permissive. If
  you ship a binary, include [`NOTICE`](../NOTICE): the JPEG library's license
  asks for that acknowledgement.

[rayon]: https://docs.rs/rayon
