# Current task: finish "Files, uploads, and thumbnails" in TODO.md

Status: **in progress, does not compile yet** (`src/thumbnail/jpeg.rs` is missing,
`lib.rs` doesn't declare `mod thumbnail`, and the CLI, Python, and clone
changes aren't written). Nothing is committed. `git status` shows all changes.

## The request

1. File storage location flag on server start. By default, files are stored in
   SQLite with a 64 MiB limit. If a path is given, the server reads and writes
   file bytes **only** from that path, ignores SQLite bytes, and has no size
   limit. Document this.
2. Clone mode that downloads files (Attachments, thumbnails, filmstrips), into
   SQLite (64 MiB limit) or into a directory.
3. Serve file data, and make every URL for uploaded data point at fake-sg's
   serving endpoints.
4. Legacy `/upload/get_thumbnail_url` route.
5. Match Shotgun's thumbnail resizing pixel for pixel.
6. Accept undecodable thumbnails (for example, a PNG with a bad CRC) like Shotgun.
7. Tests for everything; real-server behavior settles any question (1:1 API compatibility).

The local reference server's credentials are in `.env`. `db.sqlite` was copied
into this worktree; both files are git-ignored.

## Done earlier (previous turn, uncommitted)

- Removed the S3 TODO item.
- Added a comment in `src/shotgun_api.rs` `server_info()`: S3 must stay off
  until fake-sg implements the S3 upload endpoints.
- `python_tests/test_authentication.py` asserts `s3_enabled_upload_types == {}`.

## Line endings

The working tree is **CRLF**. Edit with the Edit tool, or with a script that
preserves CRLF. Python `open()` in text mode with `newline=''` silently
writes LF. Already fixed for the files touched so far; check new files
(`src/thumbnail*.rs` were written with the Write tool, so check their endings
too).

## Real-server findings (probed on the local reference server, 8.87)

### Thumbnail uploads (`/upload/publish_thumbnail`)
- The file type comes from its contents; the file name and declared type are ignored.
- Accepted even when damaged: PNG (signature + `IHDR` at bytes 12..16), JPEG
  (`FF D8 FF`), GIF87a/89a, TIFF (`II*\0` 24 bytes accepted; `MM\0*` 12 bytes
  rejected), BMP with a real DIB header, DPX (`SDPX`), EXR (`76 2F 31 01`), TGA.
- Rejection body: `0\nError(s) in creating thumbnail: The file must be an image not a <type>\n`.
  The type is named for text/plain (also RTF), application/pdf,
  application/zip, video/mp4, video/quicktime. There's no type (`...must be an image\n`)
  for HTML, SVG, XML, JSON, WebP, ICO, HEIC, JP2, PSD, gzip, PostScript, NUL
  bytes, other binary data, and a bare 8-byte PNG signature. One oddity
  isn't matched: `BM` followed by zeros → text/plain.
- An accepted but undecodable image still gets a thumbnail ID, and `image` is
  set to `/thumbnail/api_image/<id>`. Fetching it gives
  `404 text/html "File not found"`. Undecodable filmstrips store the raw bytes.
- Success body: `1:<id>\nImage added to <entity display name>\n`. fake-sg still
  returns `1:<id>`. The client ignores the extra text, and there is no display-name
  helper, so it was left out.
- Filmstrip URLs are `/thumbnail/filmstrip/<Type>/<id>?<thumbnail id>`; fake-sg
  omits the `?<id>`. Not fixed; possible follow-up. The real server serves
  filmstrips as `image/jpeg` even for PNG bytes, and needs a session cookie
  (without one it returns the login HTML).

### `/upload/get_thumbnail_url`
- `shotgun_api3` only calls it for servers older than 3.3.0, so it's never called against fake-sg.
- GET/PUT → `405 text/html "Method 'GET' is not allowed."`, HEAD → 405 with an empty body.
  Same 405 text for GET on `/upload/upload_file`.
- POST with params in the query or the form body (both work). All answers are 200 `text/html; charset=utf-8`.
  Credentials are checked first: missing or bad → `0\nnot authorized\n`.
  - Either param missing or empty → `0\nmissing required parameter [ 'entity_type', 'entity_id']\n`
  - Unknown type (case sensitive) → `0\nentity_type Nope is not a valid class\n`
  - The ID is parsed like Ruby `to_i` ("abc" → 0, "-5" → -5); no record →
    `0\nentity with entity_id 0 and of entity_type Asset not found\n\n`
  - Retired records are still found.
  - With an image → `1\n/files/thumbnail/api_image/<thumbnail id>\n`. That path
    is dead on the real server; return it but don't serve it.
  - No image, cleared, or filmstrip only → `0\n1\n\n\n`

### Static thumbnail rendering: exact pipeline, verified byte- or coefficient-exact
- ImageMagick Q16 non-HDRI `ResizeImage` to 232 × round(h*232/w), min 1.
  Same size → unchanged clone.
- Filter: **Mitchell** (B=C=1/3, support 2) if enlarging (x*y > 1), any alpha
  channel (even fully opaque RGBA, LA), or colormapped source: palette PNG,
  GIF, gray PNG ≤8-bit (incl. 1-bit), gray JPEG. Otherwise **Lanczos**
  (SincFast(x/3)*SincFast(x), support 3): RGB PNG/JPEG/BMP/TIFF, 16-bit gray PNG.
- Horizontal pass first if x_factor > y_factor, else vertical first. Each pass
  rounds to Q16 (`ClampToQuantum`). Contributions: scale = max(1/f+eps, 1),
  support = scale*filter_support, bisect = (x+0.5)/f + 1e-12,
  start = trunc(max(bisect-support+0.5, 0)), stop = trunc(min(bisect+support+0.5, n)),
  weight = filter(scale⁻¹*(j-bisect+0.5)), normalized unless the density is 0 or 1.
  Alpha weighting: blend = w*(1/65535)*alpha; color = PerceptibleReciprocal(Σblend)*Σ(blend*c);
  alpha is filtered without weighting. Result: a half-transparent color keeps
  its full strength, and fully transparent → black.
- JPEG EXIF orientation is applied before resizing (orientation 6 → 232x309).
- 8-bit output: `((q+128) - ((q+128)>>8)) >> 8`.
- Output is grayscale if every Q16 pixel has R==G==B.
- Encoder: libjpeg **JDCT_IFAST**, quality 90 (standard Annex K tables
  scaled ×20/100), **optimized Huffman**, baseline SOF0, JFIF 1.01 APP0
  (units 0, density 1:1), separate DQT segments (0, then 1), DHT order
  DC0, AC0, DC1, AC1, no other markers. Sampling is 1x1 for non-JPEG sources;
  JPEG sources keep their factors (4:2:0, 4:2:2 kept). Gray output
  uses a single component, using the source's component 0 factors if the source is a JPEG.
- JPEG sources must be decoded with libjpeg ISLOW + fancy upsampling. zune-jpeg
  (the `image` crate) is off by up to 4 levels, while the `mozjpeg` crate (default-features=false, pure C,
  no NASM, builds in about 24s) matches exactly. mozjpeg's safe API can't set the
  IFAST DCT method for encoding, so the encoder is pure Rust (see below).
- Large random-noise PNGs (1000x400) made the real server time out (5 retries); ignore.

### Other
- `/file_serve/attachment/<id>` needs the `_session_id` cookie on the real server;
  thumbnails `/thumbnail/api_image/<id>` need the signed query.
- Upload >64 MiB on the real server: not probed (the user decided the SQLite mode keeps a 64 MiB limit).

## Code written so far

- `src/file_storage.rs` (new, with unit tests): `FileStorage { Sqlite (default),
  Directory(Arc<Path>) }`, `SQLITE_FILE_LIMIT`, `Contents { Bytes, File(TempPath) }`,
  `StoredFile { Bytes, Path }`, `store_attachment`, `attachment`,
  `store_thumbnail(conn, Option<id>, (type,id), filmstrip, content_type, Option<&[u8]>)`,
  `thumbnail`, `thumbnail_bytes`, `temporary_file` (in `<dir>/incoming`),
  `ensure_tables`, `table_exists`. Directory layout: `attachments/<id>`,
  `thumbnails/<id>`. SQLite rows always keep the metadata; in directory mode
  `contents` is an empty blob. An empty blob, or a missing file, means "no bytes".
- `src/lib.rs`: `ServerOptions` is now `Clone` (no longer `Copy`) and has
  `file_storage: FileStorage`; `pub mod file_storage`; `app` passes
  `&options.file_storage` to `shotgun_api::routes`.
  **TODO: add `mod thumbnail;`.**
- `src/shotgun_api.rs`: `routes(file_storage)` sets `DefaultBodyLimit` to the limit + 1 MiB
  for SQLite, and disables it for a directory.
- `src/shotgun_api/write.rs`: `upload`, `upload_thumbnail`, and `share_thumbnail` take
  `storage: &FileStorage`; `Upload.contents`, `Thumbnail.bytes: Option<Vec<u8>>`;
  the filmstrip share copies bytes through the storage.
- `src/shotgun_api/upload.rs`:
  - `parse_form` streams to a temporary file in directory mode, and enforces the 64 MiB limit with
    `too_large()` (`0:Upload is larger than the 64 MiB limit ...`).
  - `form_claim` takes `authentication: bool`.
  - `publish_thumbnail` calls `crate::thumbnail::check_type` and `render`. Filmstrips store
    raw bytes. The rejection body follows the real format.
  - The download and thumbnail routes serve through the storage (`file_response`
    streams files using `tokio_util::io::ReaderStream`); `file_not_found()` returns 404 text/html.
  - The old `render_thumbnail` and its unit tests were removed (moved to `src/thumbnail`).
- `Cargo.toml`: tokio features `fs`, `io-util`; `tokio-util = { version = "0.7", features = ["io"] }`;
  `mozjpeg = { version = "0.10", default-features = false }`; `image` features are now
  `bmp gif png tga tiff` (jpeg and webp dropped).
- `src/thumbnail.rs` (new): `render`, `Image` (Q16 samples, separate alpha), tests.
  `src/thumbnail/sniff.rs` (with tests), `decode.rs` (image crate + mozjpeg in
  `catch_unwind`, PNG/GIF/BMP/TGA colormap rules, EXIF orientation, with tests),
  `resize.rs` (ImageMagick resize, with tests).

## Remaining work

1. **`src/thumbnail/jpeg.rs`**: libjpeg-compatible baseline encoder.
   `encode(&Image, sampling: &[(u8,u8)]) -> Vec<u8>`:
   - Convert Q16 to 8-bit, detect gray, then RGB→YCbCr with jccolor's fixed-point tables
     (SCALEBITS 16; B_CB and R_CR include `CBCR_OFFSET + ONE_HALF - 1`).
   - Pad and downsample like jcprepct and jcsample: replicate the right column to
     `width_in_blocks*8*h_expand`; replicate the bottom row to a multiple of max_v; downsample
     (fullsize, h2v1 with bias 0/1, h2v2 with bias 1/2, otherwise int_downsample);
     replicate the bottom row to the iMCU height.
   - jfdctfst IFAST (DESCALE = plain `>>`, constants 98/139/181/334). Quantize with
     divisor `(q*aanscale + 1024) >> 11` and libjpeg 6b's rounding division.
   - Dummy blocks like jccoefct `compress_first_pass` (zero AC, copy DC).
   - Gather pass, then `jpeg_gen_optimal_table`, then canonical codes. Encode with 0xFF00
     stuffing, and flush with seven 1-bits.
   - MCU order: interleaved for more than one component, raster blocks for one.
   - Markers: SOI, APP0 JFIF, DQT(s), SOF0 (component ids 1,2,3), DHTs, SOS, EOI.
   - Then fix the `thumbnail.rs` test that expects 918 bytes for a solid 200,100,50 10x10 PNG.
2. Add `mod thumbnail;` to `src/lib.rs`, run `cargo build`, and fix compile errors.
3. **Exactness fixtures**: commit small synthetic source images plus the real server's
   thumbnails (for example under `python_tests/test_data/thumbnails/`; regenerate them by
   uploading to the real server), and test that fake-sg's rendering matches byte for byte.
   Cover: RGB PNG downscale (Lanczos), gray PNG (Mitchell), RGBA, palette, 16-bit gray,
   upscale, 4:2:0 JPEG, progressive JPEG, gray JPEG, EXIF orientation 6, half-alpha.
   Add a capture function to `scripts/capture_shotgun_queries.py` (synthetic data only).
4. **`get_thumbnail_url`**: replace the stub in `src/shotgun_api.rs` with
   `post(handler)` plus a 405 `Method '<M>' is not allowed.` fallback. Consider the same
   405 fallback for the other `/upload/*` POST routes. Read params from the query and the urlencoded
   body. Update `python_tests/test_server.py`, which currently expects 501 for GET.
5. **CLI and Python flags**:
   - `fake-sg db.sqlite --file-storage DIR`.
   - `start_server(..., file_storage=None)`, using `FileStorage::directory`.
   - `clone-schema --download-files` (into SQLite) and `--file-storage DIR` (download into the directory,
     which must be empty or new).
   - Python `clone_schema(..., download_files=False, file_storage=None)`.
   - Update `PYTHON_MODULE_DOC` and the docstrings.
6. **Clone downloads** (`src/schema_clone.rs` / a new `schema_clone/files.rs`), after `records::copy`:
   - Attachments with a `this_file` of link_type `upload`: download `{base}/file_serve/attachment/<id>`
     with a `_session_id` cookie (get it from `get_session_token`). Store it with the content type,
     and rewrite every `upload`-type url value with that id to `/_fake_sg/upload/<id>`.
   - `image` values: download the signed URL. Keep the id from `/thumbnail/api_image/<id>`,
     skip `/images/status/transient/` placeholders, and store the row with an explicit id;
     the value becomes `/_fake_sg/thumbnail/api_image/<id>`.
   - `filmstrip_image`: download with the cookie and store it as a filmstrip row; the value becomes
     `/_fake_sg/thumbnail/filmstrip/<T>/<id>`.
   - Send cookies only to the source origin. In SQLite mode, files over 64 MiB are a warning
     and keep the source URL. Download failures are warnings.
   - Test against `db.sqlite` or the real server via `.env` (`test_schema_clone.py` patterns).
7. **Python tests**:
   - Directory mode upload/download round trip, including a file over 64 MiB.
   - SQLite mode rejects a file over 64 MiB with the explanation.
   - Directory mode ignores SQLite bytes.
   - Thumbnail type rejections (message text).
   - An undecodable PNG is accepted, and its image URL returns 404 "File not found".
   - `get_thumbnail_url` cases.
   - Clone with downloads (both modes).
   - Check existing tests in `test_find.py` (around 7157 and 2161) still pass, for example
     the bad-thumbnail case (`b"not an image"` → text/plain rejection).
8. **Docs**:
   - README (storage modes, flags, the 64 MiB rule).
   - AGENTS.md: layout entries for `file_storage.rs` and `thumbnail/`, and the behavior summary.
   - COMPATIBILITY.md if relevant.
   - UNOFFICIAL_APIS.md if `get_thumbnail_url` belongs there.
   - TODO.md: check off or remove the finished items, and add follow-ups (filmstrip `?<id>`
     suffix, "Image added to" text, EXR/DPX rendering, `BM`+zeros sniff oddity).
9. Run `cargo fmt`, `cargo clippy --all-targets -- -D warnings` (also with `--features python`
   and the stub-gen variant), `cargo test`, `uv sync --reinstall-package fake-sg`, and
   `uv run pytest python_tests`.
