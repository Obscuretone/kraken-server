//! Locate external images already embedded in the selected Codex 0.170.0 rollout.

use super::super::{MAX_RECORD, Part, invalid, record};
use crate::workspace_file::{IMAGE_PREVIEW_LIMIT, image_extension};
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub(super) struct EmbeddedImage {
    offset: u64,
    index: usize,
    pub(super) part: Part,
    pub(super) extension: &'static str,
}

impl EmbeddedImage {
    pub(super) fn bytes(&self, rollout: &mut File) -> io::Result<Vec<u8>> {
        rollout.seek(SeekFrom::Start(self.offset))?;
        let row: Value =
            serde_json::from_slice(&record(&mut BufReader::new(rollout), MAX_RECORD)?)?;
        let (bytes, _) = decode(&row["payload"]["content"][self.index])?;
        if describe(&bytes) != self.part {
            return Err(invalid("The recorded chat image changed during export."));
        }
        Ok(bytes)
    }
}

pub(super) fn find(
    rollout: &mut File,
    bytes: u64,
    thread: &str,
    needed: &BTreeSet<PathBuf>,
) -> io::Result<BTreeMap<PathBuf, EmbeddedImage>> {
    if needed.is_empty() {
        return Ok(BTreeMap::new());
    }
    rollout.rewind()?;
    let mut reader = BufReader::new(rollout.take(bytes));
    let mut found: BTreeMap<PathBuf, EmbeddedImage> = BTreeMap::new();
    let mut previous = None;
    let mut offset = 0;
    loop {
        let line = record(&mut reader, MAX_RECORD)?;
        if line.is_empty() {
            return Ok(found);
        }
        let row: Value = serde_json::from_slice(&line)?;
        if let Some((message_offset, message)) = previous.take()
            && let Some(pairs) = paired_images(&message, &row, thread)
        {
            for (index, path) in pairs {
                if !needed.contains(path) {
                    continue;
                }
                let (bytes, extension) = decode(&message["payload"]["content"][index])?;
                let image = EmbeddedImage {
                    offset: message_offset,
                    index,
                    part: describe(&bytes),
                    extension,
                };
                if let Some(prior) = found.get(path) {
                    if prior.part != image.part {
                        return Err(invalid(
                            "An attachment path refers to different recorded images.",
                        ));
                    }
                } else {
                    found.insert(path.into(), image);
                }
            }
        }
        let message = &row["payload"];
        if row["type"] == "response_item"
            && message["type"] == "message"
            && message["role"] == "user"
        {
            previous = Some((offset, row));
        }
        offset += line.len() as u64;
    }
}

fn paired_images<'a>(
    message: &Value,
    completed: &'a Value,
    thread: &str,
) -> Option<Vec<(usize, &'a Path)>> {
    let event = &completed["payload"];
    let item = &event["item"];
    if completed["type"] != "event_msg"
        || event["type"] != "item_completed"
        || event["thread_id"] != thread
        || item["type"] != "UserMessage"
    {
        return None;
    }
    let message = &message["payload"];
    let metadata = &message["internal_chat_message_metadata_passthrough"];
    let turn = event["turn_id"].as_str()?;
    if metadata["turn_id"] != turn {
        return None;
    }
    let contents = message["content"].as_array()?;
    let kinds = metadata["content_item_kinds"].as_array()?;
    let provenance = metadata["content_item_metadata"].as_array()?;
    if contents.len() != kinds.len() || contents.len() != provenance.len() {
        return None;
    }
    let mut recorded = contents
        .iter()
        .enumerate()
        .filter(|(_, value)| value["type"] == "input_image");
    let mut pairs = Vec::new();
    for image in item["content"]
        .as_array()?
        .iter()
        .filter(|value| matches!(value["type"].as_str(), Some("local_image" | "image")))
    {
        let (index, saved) = recorded.next()?;
        if kinds[index] != "user.image" || provenance[index]["provenance"]["type"] != "user" {
            return None;
        }
        if image["type"] == "local_image" {
            pairs.push((index, Path::new(image["path"].as_str()?)));
        } else if image["image_url"].as_str()? != saved["image_url"].as_str()? {
            return None;
        }
    }
    recorded.next().is_none().then_some(pairs)
}

fn decode(image: &Value) -> io::Result<(Vec<u8>, &'static str)> {
    let (encoding, encoded) = image["image_url"]
        .as_str()
        .and_then(|url| url.split_once(','))
        .ok_or_else(|| invalid("The selected chat has no embedded attachment data."))?;
    let extension = match encoding {
        "data:image/png;base64" => "png",
        "data:image/jpeg;base64" => "jpg",
        "data:image/gif;base64" => "gif",
        "data:image/webp;base64" => "webp",
        _ => return Err(invalid("Unsupported recorded image type.")),
    };
    let mut bytes = Vec::new();
    base64::read::DecoderReader::new(encoded.as_bytes(), &STANDARD)
        .take(IMAGE_PREVIEW_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > IMAGE_PREVIEW_LIMIT || image_extension(&bytes) != Some(extension) {
        return Err(invalid("The recorded image format or size is unsupported."));
    }
    Ok((bytes, extension))
}

fn describe(bytes: &[u8]) -> Part {
    Part {
        bytes: bytes.len() as u64,
        sha256: Sha256::digest(bytes).into(),
    }
}
