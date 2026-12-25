//! Subtitles: SRT from kisskh, saved as WebVTT because browsers only read that.

use crate::kisskh::Client;
use std::path::{Path, PathBuf};
use tokio::fs;

/// "0:00:01,5 X1:0" -> "00:00:01.500"
fn time(raw: &str) -> Option<String> {
    let raw = raw.split_whitespace().next()?.replace(',', ".");
    let (clock, ms) = raw.split_once('.').unwrap_or((&raw, "0"));
    let nums: Vec<u32> = clock.split(':').map(|n| n.parse().ok()).collect::<Option<_>>()?;
    let [h, m, s] = nums[..] else { return None };
    if ms.is_empty() || !ms.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(format!("{h:02}:{m:02}:{s:02}.{:0<3.3}", ms))
}

/// Removes position codes such as {\an8}.
fn without_codes(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some((before, after)) = rest.split_once("{\\") {
        out.push_str(before);
        rest = after.split_once('}').map_or("", |(_, r)| r);
    }
    out + rest
}

/// None if this is not a readable subtitle file (some are encrypted).
fn to_vtt(srt: &str) -> Option<String> {
    let srt = srt.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let mut out = String::from("WEBVTT\n\n");
    let mut cues = 0;
    for line in srt.lines() {
        let times = line.split_once("-->").and_then(|(a, b)| Some((time(a)?, time(b)?)));
        if let Some((from, to)) = times {
            cues += 1;
            out.push_str(&format!("{from} --> {to}\n"));
        } else {
            out.push_str(&without_codes(line));
            out.push('\n');
        }
    }
    (cues > 0).then_some(out)
}

pub fn valid_lang(lang: &str) -> bool {
    (1..=12).contains(&lang.len()) && lang.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

pub fn file(video: &Path, lang: &str) -> PathBuf {
    video.with_extension(format!("{lang}.vtt"))
}

/// The languages saved next to this video.
pub async fn saved(video: &Path) -> Vec<String> {
    let mut langs = Vec::new();
    let (Some(dir), Some(stem)) = (video.parent(), video.file_stem().and_then(|s| s.to_str())) else { return langs };
    let Ok(mut entries) = fs::read_dir(dir).await else { return langs };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let lang = name.to_str().and_then(|n| n.strip_prefix(stem)?.strip_prefix('.')?.strip_suffix(".vtt"));
        langs.extend(lang.map(String::from));
    }
    langs.sort();
    langs
}

pub async fn save(client: &Client, ep_id: u64, video: &Path) -> Result<(), String> {
    for sub in client.subtitles(ep_id).await.map_err(|e| e.without_url().to_string())? {
        if !valid_lang(&sub.land) {
            continue;
        }
        let Ok(resp) = client.http.get(&sub.src).send().await.and_then(|r| r.error_for_status()) else { continue };
        let Ok(raw) = resp.bytes().await else { continue };
        if let Some(vtt) = to_vtt(&String::from_utf8_lossy(&raw)) {
            fs::write(file(video, &sub.land), vtt).await.map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_srt_into_vtt() {
        let srt = "\u{feff}1\r\n00:00:45,254 --> 00:00:48,966\r\n{\\an8}<i>Hello</i>\r\nyou\r\n\r\n2\r\n0:01:01,5 --> 0:01:02,980 X1:0\r\nBye\r\n";
        assert_eq!(
            to_vtt(srt).unwrap(),
            "WEBVTT\n\n1\n00:00:45.254 --> 00:00:48.966\n<i>Hello</i>\nyou\n\n2\n00:01:01.500 --> 00:01:02.980\nBye\n"
        );
    }

    #[test]
    fn refuses_other_files() {
        assert!(to_vtt("<html>Not found</html>").is_none());
        assert!(!valid_lang("../x"));
    }
}
