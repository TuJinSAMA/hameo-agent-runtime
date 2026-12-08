use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_tools::CapabilityError;
use hameo_tools::EffectClass;
use hameo_tools::EffectDeclaration;
use hameo_tools::EvidenceRef;
use hameo_tools::SandboxPolicy;
use hameo_tools::ToolCallContext;
use hameo_tools::ToolError;
use hameo_tools::ToolExecutionOutput;
use hameo_tools::ToolExecutionRequest;
use hameo_tools::ToolHandler;
use hameo_tools::ToolResultPart;
use hameo_tools::ToolSpec;
use hameo_tools::sha256_digest;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

use super::fs_tools::check_non_empty;
use super::fs_tools::parse_args_value;
use crate::fs::LocalFileSystem;
use crate::sandbox::LocalSandboxPolicy;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewImageArgs {
    path: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ImageInfo {
    media_type: &'static str,
    width: Option<u32>,
    height: Option<u32>,
}

/// Reads a bounded workspace image file (PNG, JPEG, GIF, or WebP), verifies magic bytes,
/// and returns multimodal image content paired with a SHA-256 [`EvidenceRef`].
#[derive(Debug)]
pub struct ViewImageTool {
    spec: ToolSpec,
    fs: Arc<LocalFileSystem>,
    policy: Arc<LocalSandboxPolicy>,
    max_image_bytes: usize,
}

impl ViewImageTool {
    /// Creates a new `view_image` tool instance.
    #[must_use]
    pub fn new(
        fs: Arc<LocalFileSystem>,
        policy: Arc<LocalSandboxPolicy>,
        max_image_bytes: usize,
    ) -> Self {
        Self {
            spec: ToolSpec {
                name: "view_image".to_owned(),
                description: "Reads a workspace image file (PNG, JPEG, GIF, or WebP) and returns it as multimodal visual input with digest provenance.".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Workspace-relative path to an image file (PNG, JPEG, GIF, or WebP)"
                        }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "workspace:fs:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            },
            fs,
            policy,
            max_image_bytes,
        }
    }

    fn parse_and_validate(arguments: &Value) -> Result<ViewImageArgs, ToolError> {
        let args: ViewImageArgs = parse_args_value("view_image", arguments)?;
        check_non_empty(&args.path, "path")?;
        if args.path.contains('\0') {
            return Err(ToolError::InvalidArguments(
                "field `path` must not contain NUL bytes".to_owned(),
            ));
        }
        Ok(args)
    }
}

impl ToolHandler for ViewImageTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        Self::parse_and_validate(arguments).map(|_| ())
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let args = Self::parse_and_validate(&request.arguments)?;
            let path = args.path.as_str();
            self.policy.permits_path(path, false)?;

            let bytes = self.fs.read_bytes_bounded(path, self.max_image_bytes)?;
            let info = detect_image_info(&bytes)?;
            let digest = sha256_digest(&bytes);
            let encoded = STANDARD.encode(&bytes);
            let byte_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);

            let dims_text = match (info.width, info.height) {
                (Some(w), Some(h)) => format!(", {w}x{h}"),
                _ => String::new(),
            };
            let summary = format!(
                "image `{path}` ({}{dims_text}, {byte_len} bytes, {digest})",
                info.media_type
            );
            let normalized_locator = path.replace('\\', "/");

            Ok(ToolExecutionOutput::from_parts(
                vec![
                    ToolResultPart::text(summary),
                    ToolResultPart::image_base64(info.media_type, encoded),
                    ToolResultPart::evidence(EvidenceRef {
                        digest: digest.clone(),
                        locator: normalized_locator,
                        media_type: info.media_type.to_owned(),
                        redacted: false,
                        byte_len: Some(byte_len),
                    }),
                ],
                false,
            )
            .with_audit_summary(format!(
                "view_image path={path} media_type={} bytes={byte_len}",
                info.media_type
            ))
            .with_metadata(json!({
                "path": path,
                "media_type": info.media_type,
                "byte_len": byte_len,
                "width": info.width,
                "height": info.height,
                "digest": digest,
            })))
        })
    }
}

fn detect_image_info(bytes: &[u8]) -> Result<ImageInfo, CapabilityError> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        if bytes.len() < 24 || &bytes[12..16] != b"IHDR" {
            return Err(CapabilityError::ExecutionFailed(
                "invalid or truncated PNG header".to_owned(),
            ));
        }
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if width == 0 || height == 0 {
            return Err(CapabilityError::ExecutionFailed(
                "invalid PNG image dimensions".to_owned(),
            ));
        }
        return Ok(ImageInfo {
            media_type: "image/png",
            width: Some(width),
            height: Some(height),
        });
    }

    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        if bytes.len() < 10 {
            return Err(CapabilityError::ExecutionFailed(
                "invalid or truncated GIF header".to_owned(),
            ));
        }
        let width = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        let height = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        if width == 0 || height == 0 {
            return Err(CapabilityError::ExecutionFailed(
                "invalid GIF image dimensions".to_owned(),
            ));
        }
        return Ok(ImageInfo {
            media_type: "image/gif",
            width: Some(width),
            height: Some(height),
        });
    }

    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let (width, height) = parse_webp_dimensions(bytes);
        return Ok(ImageInfo {
            media_type: "image/webp",
            width,
            height,
        });
    }

    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        let (width, height) = parse_jpeg_dimensions(bytes);
        return Ok(ImageInfo {
            media_type: "image/jpeg",
            width,
            height,
        });
    }

    Err(CapabilityError::ExecutionFailed(
        "unsupported or unrecognized image format (supported: PNG, JPEG, GIF, WebP)".to_owned(),
    ))
}

fn parse_webp_dimensions(bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    if bytes.len() < 20 {
        return (None, None);
    }
    let chunk = &bytes[12..16];
    if chunk == b"VP8X" && bytes.len() >= 30 {
        let w =
            1 + (u32::from(bytes[24]) | (u32::from(bytes[25]) << 8) | (u32::from(bytes[26]) << 16));
        let h =
            1 + (u32::from(bytes[27]) | (u32::from(bytes[28]) << 8) | (u32::from(bytes[29]) << 16));
        return (Some(w), Some(h));
    }
    if chunk == b"VP8L" && bytes.len() >= 25 && bytes[20] == 0x2f {
        let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
        let w = (bits & 0x3FFF) + 1;
        let h = ((bits >> 14) & 0x3FFF) + 1;
        return (Some(w), Some(h));
    }
    if chunk == b"VP8 "
        && bytes.len() >= 30
        && bytes[23] == 0x9d
        && bytes[24] == 0x01
        && bytes[25] == 0x2a
    {
        let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF);
        let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF);
        return (Some(w), Some(h));
    }
    (None, None)
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    let mut i = 2usize;
    while i + 1 < bytes.len() {
        if bytes[i] != 0xFF {
            break;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;

        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = usize::from(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof && seg_len >= 7 {
            let height = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
            let width = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
            return (Some(width), Some(height));
        }
        i += seg_len;
    }
    (None, None)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;
    use std::task::Context;
    use std::task::Poll;
    use std::task::Wake;
    use std::task::Waker;
    use std::thread;

    use hameo_protocol::CancellationToken;
    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_tools::CapabilityError;
    use hameo_tools::SandboxMode;
    use hameo_tools::ToolCallContext;
    use hameo_tools::ToolError;
    use hameo_tools::ToolExecutionRequest;
    use hameo_tools::ToolHandler;
    use hameo_tools::ToolResultPart;
    use hameo_tools::sha256_digest;
    use serde_json::json;

    use super::ViewImageTool;
    use crate::fs::LocalFileSystem;
    use crate::sandbox::LocalSandboxPolicy;

    struct ThreadWaker(thread::Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        let mut pinned = std::pin::pin!(future);
        let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            match pinned.as_mut().poll(&mut cx) {
                Poll::Ready(output) => return output,
                Poll::Pending => thread::park(),
            }
        }
    }

    // Minimal valid 1x1 PNG bytes.
    const SAMPLE_PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    #[test]
    fn loads_valid_png_jpeg_gif_webp_and_rejects_svg_or_oversized_files() {
        let root = std::env::temp_dir().join(format!("hameo-img-tool-{}", SessionId::generate()));
        fs::create_dir_all(&root).expect("create root");
        let local_fs = Arc::new(LocalFileSystem::new(&root).expect("init fs"));

        local_fs
            .write_bytes_atomic("shot.png", SAMPLE_PNG_1X1)
            .expect("write png");
        local_fs
            .write_utf8_atomic(
                "fake.png",
                "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
            )
            .expect("write fake svg");
        // Minimal GIF89a 2x3 header.
        local_fs
            .write_bytes_atomic("anim.gif", b"GIF89a\x02\x00\x03\x00\x00\x00\x00;")
            .expect("write gif");
        // Minimal JPEG with SOF0 16x9.
        local_fs
            .write_bytes_atomic(
                "photo.jpg",
                &[
                    0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x09, 0x00, 0x10, 0x03, 0x01,
                    0x11, 0x00, 0xFF, 0xD9,
                ],
            )
            .expect("write jpg");
        // Minimal WebP VP8X 4x5.
        local_fs
            .write_bytes_atomic(
                "icon.webp",
                b"RIFF\x16\x00\x00\x00WEBPVP8X\x0a\x00\x00\x00\x00\x00\x00\x00\x03\x00\x00\x04\x00\x00",
            )
            .expect("write webp");

        let policy = Arc::new(LocalSandboxPolicy::new(SandboxMode::ReadOnly, &root));
        let tool = ViewImageTool::new(Arc::clone(&local_fs), Arc::clone(&policy), 4096);
        let call_id = ToolCallId::generate();
        let ctx = ToolCallContext {
            session_id: SessionId::generate(),
            turn_id: TurnId::generate(),
            step_id: StepId::generate(),
            call_id: call_id.clone(),
            idempotency_key: None,
        };

        let out = block_on(tool.execute(
            &ctx,
            &ToolExecutionRequest {
                call_id: call_id.clone(),
                tool_name: "view_image".to_owned(),
                arguments: json!({ "path": "shot.png" }),
            },
            &CancellationToken::new(),
        ))
        .expect("view png");
        assert!(!out.is_error);
        assert_eq!(out.parts.len(), 3);
        assert!(matches!(&out.parts[0], ToolResultPart::Text { text } if text.contains("1x1")));
        assert!(matches!(
            &out.parts[1],
            ToolResultPart::ImageBase64 { media_type, data } if media_type == "image/png" && !data.is_empty()
        ));
        assert!(matches!(
            &out.parts[2],
            ToolResultPart::Evidence(ev) if ev.digest == sha256_digest(SAMPLE_PNG_1X1) && ev.media_type == "image/png"
        ));

        for (file, expected_mime, expected_w, expected_h) in [
            ("anim.gif", "image/gif", 2, 3),
            ("photo.jpg", "image/jpeg", 16, 9),
            ("icon.webp", "image/webp", 4, 5),
        ] {
            let res = block_on(tool.execute(
                &ctx,
                &ToolExecutionRequest {
                    call_id: call_id.clone(),
                    tool_name: "view_image".to_owned(),
                    arguments: json!({ "path": file }),
                },
                &CancellationToken::new(),
            ))
            .expect("view image");
            let meta = res.metadata.expect("meta");
            assert_eq!(meta["media_type"], expected_mime);
            assert_eq!(meta["width"], expected_w);
            assert_eq!(meta["height"], expected_h);
        }

        // Disguised SVG rejected via magic bytes.
        let fake_err = block_on(tool.execute(
            &ctx,
            &ToolExecutionRequest {
                call_id: call_id.clone(),
                tool_name: "view_image".to_owned(),
                arguments: json!({ "path": "fake.png" }),
            },
            &CancellationToken::new(),
        ))
        .expect_err("reject disguised svg");
        assert!(matches!(
            fake_err,
            ToolError::Capability(CapabilityError::ExecutionFailed(_))
        ));

        // Enforces max_image_bytes.
        let tiny_tool = ViewImageTool::new(local_fs, policy, 16);
        let size_err = block_on(tiny_tool.execute(
            &ctx,
            &ToolExecutionRequest {
                call_id,
                tool_name: "view_image".to_owned(),
                arguments: json!({ "path": "shot.png" }),
            },
            &CancellationToken::new(),
        ))
        .expect_err("reject oversized image");
        assert!(matches!(
            size_err,
            ToolError::Capability(CapabilityError::ExecutionFailed(_))
        ));

        let _ = fs::remove_dir_all(&root);
    }
}
