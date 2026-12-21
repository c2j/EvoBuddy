//! Rasterizing one PDF page through the platform's own PDF engine.
//!
//! The preview *policy* — which page, at what size, and whether the request
//! is allowed at all — lives in `eb_api::pdf` and is decided before anything
//! here runs. This module only turns an allowed request into pixels: on
//! macOS through CoreGraphics, which the window-server work already links,
//! and elsewhere through poppler's `pdftoppm`. A machine with neither gets a
//! refusal reason the panel shows, never a blank page.

use eb_api::pdf::PdfLimits;

/// The authoritative page count the engine reports, for a document whose
/// bytes do not say (`PdfDocument::pages()` is `0` when the page objects
/// live in compressed object streams).
pub fn page_count(bytes: &[u8]) -> Result<usize, String> {
    engine::page_count(bytes)
}

/// One page as PNG bytes, rasterized at exactly `width` × `height` pixels —
/// the size [`eb_api::pdf::PdfView::render_size`] allowed for this page and
/// zoom. `page` is 1-based.
pub fn render_page(bytes: &[u8], page: usize, width: u32, height: u32) -> Result<Vec<u8>, String> {
    engine::render_page(bytes, page, width, height)
}

/// The limits a caller should hand to the model. Kept next to the renderer
/// so the pixel cap and the rasterizer's own guard cannot drift apart.
pub fn limits() -> PdfLimits {
    PdfLimits::default()
}

#[cfg(target_os = "macos")]
mod engine {
    use std::os::raw::c_void;

    use core_foundation::base::TCFType;
    use core_foundation::data::CFData;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    type CGDataProviderRef = *mut c_void;
    type CGPDFDocumentRef = *mut c_void;
    type CGPDFPageRef = *mut c_void;
    type CGColorSpaceRef = *mut c_void;
    type CGContextRef = *mut c_void;

    /// `kCGPDFMediaBox` — the page box a preview shows.
    const MEDIA_BOX: i32 = 0;
    /// Premultiplied alpha in the high byte, 32-bit little-endian words:
    /// the memory layout cairo's `ARgb32` already uses, so the rasterized
    /// buffer can be handed to cairo without a conversion pass.
    const BITMAP_INFO: u32 = 2 | (2 << 12);

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGDataProviderCreateWithCFData(data: core_foundation::data::CFDataRef)
            -> CGDataProviderRef;
        fn CGDataProviderRelease(provider: CGDataProviderRef);
        fn CGPDFDocumentCreateWithProvider(provider: CGDataProviderRef) -> CGPDFDocumentRef;
        fn CGPDFDocumentGetNumberOfPages(document: CGPDFDocumentRef) -> usize;
        fn CGPDFDocumentGetPage(document: CGPDFDocumentRef, page: usize) -> CGPDFPageRef;
        fn CGPDFDocumentRelease(document: CGPDFDocumentRef);
        fn CGPDFPageGetBoxRect(page: CGPDFPageRef, box_: i32) -> CGRect;
        fn CGColorSpaceCreateDeviceRGB() -> CGColorSpaceRef;
        fn CGColorSpaceRelease(space: CGColorSpaceRef);
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: CGColorSpaceRef,
            bitmap_info: u32,
        ) -> CGContextRef;
        fn CGContextSetRGBFillColor(
            context: CGContextRef,
            red: f64,
            green: f64,
            blue: f64,
            alpha: f64,
        );
        fn CGContextFillRect(context: CGContextRef, rect: CGRect);
        fn CGContextScaleCTM(context: CGContextRef, sx: f64, sy: f64);
        fn CGContextTranslateCTM(context: CGContextRef, tx: f64, ty: f64);
        fn CGContextDrawPDFPage(context: CGContextRef, page: CGPDFPageRef);
        fn CGContextRelease(context: CGContextRef);
    }

    /// An opened document; releasing it releases the provider it was made
    /// from, so neither leaks when a render is refused half-way.
    struct Document {
        raw: CGPDFDocumentRef,
        provider: CGDataProviderRef,
    }

    impl Document {
        fn open(bytes: &[u8]) -> Result<Document, String> {
            let data = CFData::from_buffer(bytes);
            let provider =
                unsafe { CGDataProviderCreateWithCFData(data.as_concrete_TypeRef()) };
            if provider.is_null() {
                return Err("PDF 无法读取".to_string());
            }
            let raw = unsafe { CGPDFDocumentCreateWithProvider(provider) };
            if raw.is_null() {
                unsafe { CGDataProviderRelease(provider) };
                return Err("PDF 无法解析：不是可渲染的文档".to_string());
            }
            Ok(Document { raw, provider })
        }

        fn pages(&self) -> usize {
            unsafe { CGPDFDocumentGetNumberOfPages(self.raw) }
        }
    }

    impl Drop for Document {
        fn drop(&mut self) {
            unsafe {
                CGPDFDocumentRelease(self.raw);
                CGDataProviderRelease(self.provider);
            }
        }
    }

    pub fn page_count(bytes: &[u8]) -> Result<usize, String> {
        Ok(Document::open(bytes)?.pages())
    }

    pub fn render_page(bytes: &[u8], page: usize, width: u32, height: u32) -> Result<Vec<u8>, String> {
        if width == 0 || height == 0 {
            return Err("渲染尺寸无效".to_string());
        }
        let document = Document::open(bytes)?;
        let pages = document.pages();
        if page == 0 || page > pages {
            return Err(format!("页码超出范围：1–{pages}"));
        }
        let page_ref = unsafe { CGPDFDocumentGetPage(document.raw, page) };
        if page_ref.is_null() {
            return Err(format!("第 {page} 页无法渲染"));
        }
        let rect = unsafe { CGPDFPageGetBoxRect(page_ref, MEDIA_BOX) };
        if rect.size.width <= 0.0 || rect.size.height <= 0.0 {
            return Err(format!("第 {page} 页没有可用的页面尺寸"));
        }
        let stride = cairo::Format::ARgb32
            .stride_for_width(width)
            .map_err(|error| error.to_string())?;
        let mut pixels = vec![0u8; stride as usize * height as usize];
        // SAFETY: the buffer is `stride * height` bytes of 8-bit RGBA, which
        // is exactly what a premultiplied-first / little-endian bitmap
        // context writes; the context is released before the buffer moves
        // into the cairo surface that encodes it.
        unsafe {
            let space = CGColorSpaceCreateDeviceRGB();
            let context = CGBitmapContextCreate(
                pixels.as_mut_ptr() as *mut c_void,
                width as usize,
                height as usize,
                8,
                stride as usize,
                space,
                BITMAP_INFO,
            );
            CGColorSpaceRelease(space);
            if context.is_null() {
                return Err("无法创建位图上下文".to_string());
            }
            // A page is drawn on white: a transparent PDF page would
            // otherwise composite against whatever the panel shows behind.
            CGContextSetRGBFillColor(context, 1.0, 1.0, 1.0, 1.0);
            CGContextFillRect(
                context,
                CGRect {
                    origin: CGPoint { x: 0.0, y: 0.0 },
                    size: CGSize {
                        width: width as f64,
                        height: height as f64,
                    },
                },
            );
            CGContextScaleCTM(
                context,
                width as f64 / rect.size.width,
                height as f64 / rect.size.height,
            );
            CGContextTranslateCTM(context, -rect.origin.x, -rect.origin.y);
            CGContextDrawPDFPage(context, page_ref);
            CGContextRelease(context);
        }
        let surface = cairo::ImageSurface::create_for_data(
            pixels,
            cairo::Format::ARgb32,
            width as i32,
            height as i32,
            stride,
        )
        .map_err(|error| error.to_string())?;
        surface.flush();
        let mut png = Vec::new();
        surface
            .write_to_png(&mut png)
            .map_err(|error| error.to_string())?;
        Ok(png)
    }
}

/// A private directory one render works in.
///
/// The poppler path used to write `temp/evobuddy-pdf-in.pdf-<pid>-<n>`: a
/// name anyone can predict, opened without `O_EXCL`, so a symlink planted
/// ahead of time turned one render into an arbitrary write under the user's
/// own permissions. Every render now gets a directory of its own, created
/// with `DirBuilder` in mode 0700 under a random name — creating a directory
/// fails on anything that already exists, symlink included, so nothing is
/// ever written through a path someone else chose — and the whole directory
/// goes away when the render ends.
#[allow(dead_code)]
mod scratch {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    pub(super) struct Scratch {
        path: PathBuf,
    }

    impl Scratch {
        pub(super) fn new() -> Result<Scratch, String> {
            let base = std::env::temp_dir();
            for _ in 0..16 {
                let path = base.join(format!("evobuddy-pdf-{}", random_name()));
                let mut builder = std::fs::DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                match builder.create(&path) {
                    Ok(()) => return Ok(Scratch { path }),
                    // Someone else holds that name — a collision, or a
                    // pre-planted symlink. Never write through it; take
                    // another name.
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error.to_string()),
                }
            }
            Err("无法创建 PDF 渲染的临时目录".to_string())
        }

        pub(super) fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// 128 bits from the system CSPRNG, hex-encoded. The name has to be
    /// unguessable: a predictable one is exactly what made the old path
    /// plantable.
    fn random_name() -> String {
        use std::io::Read;
        #[cfg(test)]
        let force_fallback = std::env::var_os("EB_PDF_RENDER_RAND_TEST_FALLBACK").is_some();
        #[cfg(not(test))]
        let force_fallback = false;
        if !force_fallback {
            let mut bytes = [0u8; 16];
            if let Ok(mut source) = std::fs::File::open("/dev/urandom") {
                if source.read_exact(&mut bytes).is_ok() {
                    return hex(&bytes);
                }
            }
        }
        // No CSPRNG to read: mix what still differs between two renders
        // (clock, stack address, counter) and let the existence check reject a
        // collision. The process id stays out, matching the kernel's fallback.
        let nanos = fallback_nanos();
        let stack = fallback_stack_address();
        let mut state = (nanos as u64)
            ^ ((nanos >> 64) as u64).rotate_left(29)
            ^ stack.wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ COUNTER
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let mut bytes = [0u8; 16];
        for chunk in bytes.chunks_mut(8) {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            chunk.copy_from_slice(&state.to_le_bytes());
        }
        hex(&bytes)
    }

    fn fallback_nanos() -> u128 {
        #[cfg(test)]
        if let Some(nanos) = std::env::var("EB_PDF_RENDER_RAND_TEST_NANOS")
            .ok()
            .and_then(|value| value.parse::<u128>().ok())
        {
            return nanos;
        }
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default()
    }

    fn fallback_stack_address() -> u64 {
        #[cfg(test)]
        if let Some(stack) = std::env::var("EB_PDF_RENDER_RAND_TEST_STACK")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
        {
            return stack;
        }
        let probe = 0u8;
        std::hint::black_box(&probe) as *const u8 as u64
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

/// Everywhere but macOS: poppler, when it is installed. The refusal says
/// what is missing rather than leaving the panel blank.
#[cfg(not(target_os = "macos"))]
mod engine {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::scratch::Scratch;

    fn write_input(dir: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
        let path = dir.join("in.pdf");
        std::fs::write(&path, bytes).map_err(|error| error.to_string())?;
        Ok(path)
    }

    pub fn page_count(bytes: &[u8]) -> Result<usize, String> {
        let scratch = Scratch::new()?;
        let input = write_input(scratch.path(), bytes)?;
        let output = Command::new("pdfinfo").arg(&input).output();
        let output = output.map_err(|_| "未找到 pdfinfo（poppler），无法解析页数".to_string())?;
        let text = String::from_utf8_lossy(&output.stdout);
        text.lines()
            .find_map(|line| line.strip_prefix("Pages:"))
            .and_then(|value| value.trim().parse().ok())
            .ok_or_else(|| "无法解析页数".to_string())
    }

    pub fn render_page(
        bytes: &[u8],
        page: usize,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>, String> {
        if width == 0 || height == 0 {
            return Err("渲染尺寸无效".to_string());
        }
        let scratch = Scratch::new()?;
        let input = write_input(scratch.path(), bytes)?;
        let prefix = scratch.path().join("page");
        let output = Command::new("pdftoppm")
            .arg("-f")
            .arg(page.to_string())
            .arg("-l")
            .arg(page.to_string())
            .arg("-scale-to-x")
            .arg(width.to_string())
            .arg("-scale-to-y")
            .arg(height.to_string())
            .arg("-png")
            .arg("-singlefile")
            .arg(&input)
            .arg(&prefix)
            .output();
        let output = output.map_err(|_| "未找到 pdftoppm（poppler），无法渲染 PDF 页面".to_string())?;
        if !output.status.success() {
            return Err(format!(
                "第 {page} 页渲染失败：{}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        std::fs::read(prefix.with_extension("png")).map_err(|error| error.to_string())
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// A one-page PDF whose page draws a black square, with a correct xref
    /// table so the platform engine accepts it.
    fn document() -> Vec<u8> {
        let objects: [&str; 4] = [
            "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
            "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R /Resources << >> >>\nendobj\n",
            "4 0 obj\n<< /Length 44 >>\nstream\n0 0 0 rg 20 20 100 60 re f\nendstream\nendobj\n",
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for object in objects {
            offsets.push(out.len());
            out.extend_from_slice(object.as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
        out.extend_from_slice(b"0000000000 65535 f \n");
        for offset in &offsets {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    #[test]
    fn the_engine_reports_the_page_count_the_bytes_hide() {
        let bytes = document();
        assert_eq!(page_count(&bytes).expect("page count"), 1);
    }

    #[test]
    fn a_page_renders_at_the_requested_size() {
        let bytes = document();
        let png = render_page(&bytes, 1, 200, 100).expect("render");
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let decoded = crate::images::decode_bytes(&png).expect("decode");
        assert_eq!((decoded.pixbuf.width(), decoded.pixbuf.height()), (200, 100));
    }

    #[test]
    fn a_page_the_document_does_not_have_is_refused() {
        let bytes = document();
        assert!(render_page(&bytes, 2, 200, 100).is_err());
        assert!(render_page(&bytes, 0, 200, 100).is_err());
        assert!(render_page(&bytes, 1, 0, 100).is_err());
    }

    #[test]
    fn bytes_that_are_not_a_pdf_are_refused() {
        assert!(page_count(b"not a pdf at all").is_err());
        assert!(render_page(b"not a pdf at all", 1, 10, 10).is_err());
    }
}

#[cfg(test)]
mod scratch_tests {
    use super::scratch::Scratch;

    #[test]
    fn a_scratch_directory_is_private_and_disappears() {
        let scratch = Scratch::new().expect("a scratch directory");
        let path = scratch.path().to_path_buf();
        assert!(path.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "nobody else may enter the directory");
        }
        std::fs::write(path.join("in.pdf"), b"bytes").expect("write");
        drop(scratch);
        assert!(!path.exists(), "the whole directory goes away");
    }

    #[test]
    fn two_renders_in_parallel_never_share_a_directory() {
        let renders: Vec<_> = (0u8..2)
            .map(|index| {
                std::thread::spawn(move || {
                    let scratch = Scratch::new().expect("a scratch directory");
                    let path = scratch.path().to_path_buf();
                    let input = path.join("in.pdf");
                    std::fs::write(&input, vec![index; 64]).expect("write");
                    // The other render cannot have touched this one.
                    let read = std::fs::read(&input).expect("read");
                    assert!(read.iter().all(|byte| *byte == index));
                    path
                })
            })
            .collect();
        let paths: Vec<_> = renders
            .into_iter()
            .map(|render| render.join().expect("render finished"))
            .collect();
        assert_ne!(paths[0], paths[1], "two renders, two directories");
        assert!(paths.iter().all(|path| !path.exists()), "both cleaned up");
    }

    #[test]
    fn scratch_names_are_not_predictable() {
        let names: Vec<String> = (0..8)
            .map(|_| {
                let scratch = Scratch::new().expect("a scratch directory");
                scratch
                    .path()
                    .file_name()
                    .expect("a name")
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        let mut unique = names.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), names.len(), "every name differs");
        // The symlink-planting attack needs the EXACT path, so assert no
        // name equals a pid-derived predictable construction. A substring
        // heuristic is meaningless on hex names: any 4-digit decimal pid
        // appears in 32 hex chars with near certainty.
        let pid = std::process::id().to_string();
        let predictable: Vec<String> = (0..8)
            .flat_map(|n| {
                [
                    format!("evobuddy-pdf-in-{pid}-{n}"),
                    format!("evobuddy-pdf-out-{pid}-{n}"),
                    format!("evobuddy-pdf-{pid}-{n}"),
                ]
            })
            .collect();
        assert!(
            names.iter().all(|name| !predictable.iter().any(|p| name == p)),
            "the name must not be derivable from the process id"
        );
        assert!(
            names.iter().all(|name| name.len() >= "evobuddy-pdf-".len() + 32),
            "128 bits of entropy in the name"
        );
    }

    /// The fallback name must carry no process id. Child processes run the
    /// real `Scratch::new` -> `random_name` path with the same clock/stack
    /// inputs; a pid mixed into the fallback makes their names diverge.
    #[test]
    fn scratch_names_carry_no_process_id_in_the_fallback() {
        const TEST: &str = "pdf_render::scratch_tests::scratch_names_carry_no_process_id_in_the_fallback";
        const NANOS: &str = "1700000000123456789";
        const STACK: &str = "987654321";
        if std::env::var_os("EB_PDF_RENDER_RAND_TEST_FALLBACK").is_some() {
            let scratch = Scratch::new().expect("a scratch directory");
            let name = scratch
                .path()
                .file_name()
                .expect("a name")
                .to_string_lossy()
                .into_owned();
            println!("RAND_PID={}", std::process::id());
            println!("RAND_NAME={name}");
            return;
        }

        let exe = std::env::current_exe().expect("the test binary");
        let mut seen: Vec<(u32, String)> = Vec::new();
        for _ in 0..6 {
            let out = std::process::Command::new(&exe)
                .args(["--exact", TEST, "--nocapture"])
                .env("EB_PDF_RENDER_RAND_TEST_FALLBACK", "1")
                .env("EB_PDF_RENDER_RAND_TEST_NANOS", NANOS)
                .env("EB_PDF_RENDER_RAND_TEST_STACK", STACK)
                .output()
                .expect("the child test binary runs");
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = String::from_utf8_lossy(&out.stdout);
            let field = |key: &str| {
                text.lines()
                    .find_map(|line| line.strip_prefix(key))
                    .unwrap_or_else(|| panic!("the child printed no {key}: {text}"))
                    .to_string()
            };
            seen.push((field("RAND_PID=").parse().unwrap(), field("RAND_NAME=")));
            if seen.iter().any(|(pid, _)| *pid != seen[0].0) {
                break;
            }
        }
        let first = seen[0].clone();
        assert!(
            seen.iter().any(|(pid, _)| *pid != first.0),
            "the probe needs two different processes: {seen:?}"
        );
        for (pid, name) in &seen {
            assert_eq!(name, &first.1, "pid {pid} derived another name: {seen:?}");
        }
        assert!(
            first.1.starts_with("evobuddy-pdf-")
                && first.1.len() == "evobuddy-pdf-".len() + 32,
            "unexpected scratch name: {}",
            first.1
        );
    }
}
