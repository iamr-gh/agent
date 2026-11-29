//! Chat attachments and the local desktop clipboard. Terminal paste itself is text-only.
use base64::prelude::*;
use llm_api::Message;
use serde_json::json;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const LIMIT: usize = 2 * 1024 * 1024;
const MAX_IMAGES: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct Image {
    mime: &'static str,
    data: String,
    bytes: usize,
}

impl Image {
    pub(super) fn new(raw: &[u8]) -> Result<Self, &'static str> {
        let mime = if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
            "image/png"
        } else if raw.starts_with(b"\xff\xd8\xff") {
            "image/jpeg"
        } else {
            return Err("Clipboard does not contain a PNG or JPEG image");
        };
        Ok(Self {
            mime,
            data: BASE64_STANDARD.encode(raw),
            bytes: raw.len(),
        })
    }
}

#[derive(Default)]
pub(super) struct Attachments {
    pub(super) images: Vec<Image>,
    notice: Option<&'static str>,
}

fn label(count: usize) -> String {
    match count {
        0 => String::new(),
        1 => "[Image] ".into(),
        _ => format!("[{count} images] "),
    }
}

impl Attachments {
    pub(super) fn prefix(&self) -> String {
        let mut prefix = label(self.images.len());
        if let Some(notice) = self.notice {
            prefix.push_str(&format!("[{notice}] "));
        }
        prefix
    }

    pub(super) fn key(&mut self, byte: u8, text_empty: bool) -> bool {
        match byte {
            22 => {
                self.notice = self.attach(clipboard).err();
                true
            }
            7 => {
                self.images.pop();
                self.notice = None;
                true
            }
            // Don't interpret Ctrl-D as EOF while there's an image draft.
            4 => text_empty && !self.images.is_empty(),
            _ => false,
        }
    }

    fn attach(
        &mut self,
        read: impl FnOnce(usize) -> Result<Image, &'static str>,
    ) -> Result<(), &'static str> {
        let remaining = LIMIT - self.images.iter().map(|image| image.bytes).sum::<usize>();
        if self.images.len() >= MAX_IMAGES || remaining == 0 {
            return Err("Image limit reached; Ctrl-G removes the last image");
        }
        self.images.push(read(remaining)?);
        Ok(())
    }

    pub(super) fn preview(&self, text: &str) -> String {
        format!("{}{text}", label(self.images.len()))
    }

    pub(super) fn submit(&mut self, text: String) -> Prompt {
        Prompt {
            text,
            images: std::mem::take(self).images,
        }
    }
}

#[derive(Default)]
pub(super) struct Prompt {
    pub(super) text: String,
    pub(super) images: Vec<Image>,
}

impl Prompt {
    pub(super) fn eof(&self) -> bool {
        self.text.is_empty() && self.images.is_empty()
    }

    pub(super) fn has_content(&self) -> bool {
        !self.text.trim().is_empty() || !self.images.is_empty()
    }

    pub(super) fn preview(&self) -> String {
        format!("{}{}", label(self.images.len()), self.text)
    }

    pub(super) fn into_message(self) -> Message {
        let mut content = Vec::new();
        if self.images.is_empty() || !self.text.trim().is_empty() {
            content.push(json!({"type":"text","text":self.text}));
        }
        content.extend(
            self.images
                .into_iter()
                .map(|image| json!({"type":"image","mime_type":image.mime,"data":image.data})),
        );
        Message {
            role: "user".into(),
            replay: None,
            content,
        }
    }
}

const NO_IMAGE: &str = "No clipboard image (PNG or JPEG)";
const TOO_LARGE: &str = "Clipboard image exceeds remaining 2 MiB draft budget";

fn clipboard(limit: usize) -> Result<Image, &'static str> {
    let deadline = Instant::now() + TIMEOUT;
    if cfg!(target_os = "macos") {
        // Read the pasteboard without altering it or writing the image to disk.
        // AppKit exposes some screenshots as TIFF; convert those to PNG.
        let script = r#"
ObjC.import('AppKit');
const pb = $.NSPasteboard.generalPasteboard;
let data = pb.dataForType('public.png');
if (data.isNil()) data = pb.dataForType('public.jpeg');
if (data.isNil()) {
    const tiff = pb.dataForType('public.tiff');
    if (!tiff.isNil()) {
        const bitmap = $.NSBitmapImageRep.imageRepWithData(tiff);
        if (!bitmap.isNil()) data = bitmap.representationUsingTypeProperties(4, $.NSDictionary.dictionary);
    }
}
data.isNil() ? '' : ObjC.unwrap(data.base64EncodedStringWithOptions(0));
"#;
        let encoded = capture(
            Command::new("/usr/bin/osascript").args(["-l", "JavaScript", "-e", script]),
            limit.div_ceil(3) * 4 + 1,
            deadline,
        )?;
        let raw = BASE64_STANDARD
            .decode(encoded.trim_ascii())
            .map_err(|_| NO_IMAGE)?;
        if raw.len() > limit {
            return Err(TOO_LARGE);
        }
        return Image::new(&raw);
    }
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let x11 = std::env::var_os("DISPLAY").is_some();
    if !wayland && !x11 {
        return Err("No local graphical clipboard available");
    }
    for (available, program, args) in [
        (wayland, "wl-paste", ["--no-newline", "--type"].as_slice()),
        (
            x11,
            "xclip",
            ["-selection", "clipboard", "-out", "-target"].as_slice(),
        ),
    ] {
        if !available {
            continue;
        }
        let mut missing = false;
        for mime in ["image/png", "image/jpeg"] {
            match capture(Command::new(program).args(args).arg(mime), limit, deadline) {
                Ok(raw) => return Image::new(&raw),
                Err(NO_IMAGE) => continue,
                Err(MISSING) => {
                    missing = true;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        // Prefer the native Wayland selection when available, even if it only
        // contains text (XWayland could still own an older image).
        if !missing {
            return Err(NO_IMAGE);
        }
    }
    Err("Install wl-clipboard (Wayland) or xclip (X11) to paste images")
}

const MISSING: &str = "Clipboard helper not installed";
const TIMED_OUT: &str = "Clipboard read timed out";

// Bound both the output and the wait, even if the clipboard owner never responds.
fn capture(
    command: &mut Command,
    limit: usize,
    deadline: Instant,
) -> Result<Vec<u8>, &'static str> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                MISSING
            } else {
                NO_IMAGE
            }
        })?;
    let mut pipe = child.stdout.take().unwrap();
    let result = (|| {
        let mut output = Vec::new();
        let mut buf = [0; 8192];
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(TIMED_OUT);
            }
            let mut fd = libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: fd describes a live child pipe and poll borrows it for this call.
            let ready = unsafe { libc::poll(&mut fd, 1, remaining.as_millis() as i32 + 1) };
            if ready == 0 {
                return Err(TIMED_OUT);
            }
            if ready < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(NO_IMAGE);
            }
            let n = pipe.read(&mut buf).map_err(|_| NO_IMAGE)?;
            if n == 0 {
                break;
            }
            if output.len() + n > limit {
                return Err(TOO_LARGE);
            }
            output.extend_from_slice(&buf[..n]);
        }
        loop {
            if let Some(status) = child.try_wait().map_err(|_| NO_IMAGE)? {
                return if status.success() && !output.is_empty() {
                    Ok(output)
                } else {
                    Err(NO_IMAGE)
                };
            }
            if Instant::now() >= deadline {
                return Err(TIMED_OUT);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use llm_api::{Provider, encode};

    #[test]
    fn clipboard_prompt_encodes_for_all_providers() {
        let mut attachments = Attachments::default();
        attachments
            .attach(|_| Image::new(b"\x89PNG\r\n\x1a\n"))
            .unwrap();
        attachments.attach(|_| Image::new(b"\xff\xd8\xff")).unwrap();
        assert_eq!(attachments.preview(""), "[2 images] ");
        assert!(attachments.key(7, true));
        let prompt = attachments.submit("\n".into());
        assert!(attachments.images.is_empty());
        let mut request = crate::tests::request();
        request.messages = vec![prompt.into_message()];
        let body = encode(Provider::Anthropic, &request).unwrap();
        assert_eq!(
            body["messages"][0]["content"],
            json!([{
                "type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgo="}
            }])
        );
        for provider in [Provider::Openai, Provider::Codex, Provider::Openrouter] {
            let body = encode(provider, &request).unwrap();
            assert_eq!(body["input"][0]["content"][0]["type"], "input_image");
            assert_eq!(
                body["input"][0]["content"][0]["image_url"],
                "data:image/png;base64,iVBORw0KGgo="
            );
        }
    }

    #[test]
    fn capture_caps_output_and_wait_time() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf 12345"]);
        assert_eq!(
            capture(&mut command, 4, Instant::now() + TIMEOUT),
            Err(TOO_LARGE)
        );
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exec sleep 5"]);
        assert_eq!(
            capture(&mut command, 4, Instant::now() + Duration::from_millis(50)),
            Err(TIMED_OUT)
        );
    }
}
