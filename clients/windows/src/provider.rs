//! Provider boundary for Primus chat. Gemini transport is delegated to the
//! repository's existing Python provider through a private JSON-lines bridge.
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};

static CHILD: OnceLock<Mutex<Option<Child>>> = OnceLock::new();

pub fn cancel() {
    if let Some(child) = CHILD.get() {
        if let Ok(mut child) = child.lock() {
            if let Some(process) = child.as_mut() {
                let _ = process.kill();
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

/// Ephemeral image input passed to a provider. The caller owns the bytes and
/// this type has no persistence or logging behavior.
#[derive(Clone, Debug)]
pub struct ImageInput {
    pub mime_type: &'static str,
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug)]
pub enum Event {
    Delta(String),
    Complete,
    Error(String),
}

/// Shared contract for streaming cloud and future local text providers.
pub trait ChatProvider {
    fn stream(
        &self,
        model: &str,
        api_key: &str,
        messages: &[ChatMessage],
        emit: &mut dyn FnMut(Event),
    ) -> Result<(), String>;

    fn stream_with_images(
        &self,
        model: &str,
        api_key: &str,
        messages: &[ChatMessage],
        images: &[ImageInput],
        emit: &mut dyn FnMut(Event),
    ) -> Result<(), String> {
        if images.is_empty() {
            self.stream(model, api_key, messages, emit)
        } else {
            Err("This provider does not support image input.".into())
        }
    }
}

pub struct GeminiProvider;

impl ChatProvider for GeminiProvider {
    fn stream(
        &self,
        model: &str,
        api_key: &str,
        messages: &[ChatMessage],
        emit: &mut dyn FnMut(Event),
    ) -> Result<(), String> {
        self.stream_request(model, api_key, messages, &[], emit)
    }

    fn stream_with_images(
        &self,
        model: &str,
        api_key: &str,
        messages: &[ChatMessage],
        images: &[ImageInput],
        emit: &mut dyn FnMut(Event),
    ) -> Result<(), String> {
        self.stream_request(model, api_key, messages, images, emit)
    }
}

impl GeminiProvider {
    fn stream_request(
        &self,
        model: &str,
        api_key: &str,
        messages: &[ChatMessage],
        images: &[ImageInput],
        emit: &mut dyn FnMut(Event),
    ) -> Result<(), String> {
        let exe = std::env::current_exe().ok();
        let bundled = exe
            .as_ref()
            .and_then(|p| {
                p.parent()
                    .map(|p| p.join("..").join("brain").join("python").join("python.exe"))
            })
            .filter(|p| p.exists());
        let dev_root = exe.as_ref().and_then(|exe| {
            exe.ancestors()
                .find(|root| root.join("src/freefall/primus_chat.py").exists())
                .map(PathBuf::from)
        });
        let dev_python = dev_root
            .as_ref()
            .map(|root| root.join(".venv").join("Scripts").join("python.exe"))
            .filter(|p| p.exists());

        let (python, isolated, workdir) = if let Some(python) = bundled {
            (python, true, None)
        } else if let (Some(python), Some(root)) = (dev_python, dev_root) {
            (python, false, Some(root))
        } else {
            ("python".into(), true, None)
        };
        let mut command = Command::new(python);
        if isolated {
            command.args(["-I", "-B"]);
        } else {
            command.arg("-B");
        }
        command.args(["-m", "freefall.primus_chat"]);
        // CREATE_NO_WINDOW: no console flashes up for each reply.
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
        if let Some(root) = workdir {
            command.current_dir(root);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| {
                "Could not start the Gemini provider. Check the bundled runtime or Python setup.".to_string()
            })?;
        let turns: Vec<_> = messages
            .iter()
            .map(|m| serde_json::json!({"role":m.role,"content":m.content}))
            .collect();
        let image_inputs:Vec<_>=images.iter().map(|image|serde_json::json!({"mime_type":image.mime_type,"width":image.width,"height":image.height,"data":base64(&image.jpeg)})).collect();
        let request = serde_json::json!({"model":model,"api_key":api_key,"messages":turns,"images":image_inputs});
        let input = serde_json::to_vec(&request).map_err(|_| "Could not encode conversation.".to_string())?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(&input)
                .map_err(|_| "Could not send the request to the provider.".to_string())?;
        }
        let output = child.stdout.take().ok_or("Provider output was unavailable.")?;
        let slot = CHILD.get_or_init(|| Mutex::new(None));
        if let Ok(mut current) = slot.lock() {
            *current = Some(child);
        }
        let mut got_event = false;
        for line in BufReader::new(output).lines() {
            let line = line.map_err(|_| "Provider connection ended unexpectedly.".to_string())?;
            let value: serde_json::Value =
                serde_json::from_str(&line).map_err(|_| "Provider returned a malformed response.".to_string())?;
            got_event = true;
            match value["type"].as_str() {
                Some("delta") => emit(Event::Delta(value["text"].as_str().unwrap_or_default().to_owned())),
                Some("complete") => emit(Event::Complete),
                Some("error") => emit(Event::Error(
                    value["message"].as_str().unwrap_or("Gemini request failed.").to_owned(),
                )),
                _ => return Err("Provider returned an unknown response event.".into()),
            }
        }
        let mut status = None;
        if let Ok(mut current) = slot.lock() {
            if let Some(mut process) = current.take() {
                status = process.wait().ok();
            }
        }
        if !got_event {
            return Err(if status.is_some_and(|s| s.success()) {
                "Gemini provider ended without a response. Check the Python installation."
            } else {
                "Gemini provider process failed before connecting. Check the Python installation."
            }
            .into());
        }
        Ok(())
    }
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = *chunk.get(1).unwrap_or(&0);
        let c = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(a >> 2) as usize] as char);
        out.push(TABLE[(((a & 3) << 4) | (b >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b & 15) << 2) | (c >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(c & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn base64_image_wire_encoding_is_standard() {
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
    }
}
