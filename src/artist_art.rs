// SPDX-FileCopyrightText: 2026 EON-DE Contributors
// SPDX-License-Identifier: GPL-3.0-or-later
//
// Resolves a rotating gallery of up to 20 full-bleed Artist background photos for EON Music.
// Lookup order (100% open, zero API key required, persistent disk cache):
//   1. Local artist/fanart/backdrop images in track or parent artist folder
//   2. Persistent gallery cache ($XDG_CACHE_HOME/eon-music/artists/<sha256>/0.img..19.img)
//   3. TheAudioDB public fanart (widescreen 16:9 artist fanart 1-4 + thumbs)
//   4. Wikipedia REST API (en + uk page/summary + page/media-list)
//   5. Wikimedia Commons multi-photo search (general + live/concert >= 550px wide)
//   6. Deezer public artist search (picture_xl) + MusicBrainz/Wikidata P18
//   7. Graceful offline fallback to the song's cached cover art

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use log::debug;
use sha2::{Digest, Sha256};

const USER_AGENT: &str = "EON-Music/2026.2 (https://github.com/Alkansius/EON-Music)";
const MISS_TTL_SECS: u64 = 12 * 3600;
const MAX_GALLERY_PHOTOS: usize = 20;

fn cache_dir() -> PathBuf {
    let base = std::env::var("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
            PathBuf::from(home).join(".cache")
        });
    let dir = base.join("eon-music").join("artists");
    let _ = fs::create_dir_all(&dir);
    dir
}

fn primary_artist(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    for sep in [
        " feat. ", " Feat. ", " FEAT. ", " ft. ", " Ft. ", " FT. ", " featuring ", " x ", " × ",
        ";", "/",
    ] {
        if let Some((head, _)) = s.split_once(sep) {
            s = head.trim().to_string();
        }
    }
    if let Some((head, _)) = s.split_once(',') {
        let h = head.trim();
        if h.len() >= 2 {
            s = h.to_string();
        }
    }
    s
}

fn artist_hash(artist: &str) -> String {
    let mut h = Sha256::new();
    h.update(artist.to_ascii_lowercase().as_bytes());
    format!("{:x}", h.finalize())
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn curl_json(url: &str, saw_online: &mut bool) -> Option<serde_json::Value> {
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "6",
            "-A",
            USER_AGENT,
            "-H",
            "Accept: application/json",
            url,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    *saw_online = true;
    serde_json::from_slice(&out.stdout).ok()
}

fn curl_download(url: &str, dest: &Path) -> bool {
    let tmp = dest.with_extension("tmp");
    let ok = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "10",
            "-A",
            USER_AGENT,
            "-o",
            &tmp.to_string_lossy(),
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if ok {
        if let Ok(meta) = fs::metadata(&tmp) {
            if meta.len() >= 4096 && fs::rename(&tmp, dest).is_ok() {
                return true;
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    false
}

fn is_good_photo_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    if !lower.starts_with("http") {
        return false;
    }
    for bad in [
        ".svg",
        ".gif",
        ".ogg",
        ".ogv",
        ".webm",
        ".pdf",
        "disambig",
        "flag_of_",
        "commons-logo",
        "wiki-logo",
        "ambox",
        "question_book",
        "symbol_",
        "map_of_",
        "signature",
        "autograph",
        "logo",
        "wordmark",
    ] {
        if lower.contains(bad) {
            return false;
        }
    }
    true
}

fn find_local_artist_photos(song_path: Option<&Path>) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Some(song_dir) = song_path.and_then(|p| p.parent()) else {
        return found;
    };
    let prefixes = ["artist", "fanart", "backdrop", "band", "photo", "live", "concert"];
    let exts = ["jpg", "jpeg", "png", "webp"];
    for dir in [Some(song_dir), song_dir.parent()] {
        let Some(d) = dir else { continue };
        let Ok(rd) = fs::read_dir(d) else { continue };
        let mut names: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        names.sort();
        for p in names {
            if !p.is_file() {
                continue;
            }
            let stem = p
                .file_stem()
                .map(|s| s.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            let ext = p
                .extension()
                .map(|s| s.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if exts.contains(&ext.as_str()) && prefixes.iter().any(|pre| stem.starts_with(pre)) {
                found.push(p);
                if found.len() >= MAX_GALLERY_PHOTOS {
                    return found;
                }
            }
        }
    }
    found
}

fn fetch_from_wikipedia(artist: &str, saw_online: &mut bool) -> Vec<String> {
    let mut urls = Vec::new();
    let title = percent_encode(&artist.replace(' ', "_"));
    for lang in ["en", "uk"] {
        let summary_url = format!(
            "https://{}.wikipedia.org/api/rest_v1/page/summary/{}",
            lang, title
        );
        if let Some(json) = curl_json(&summary_url, saw_online) {
            if let Some(t) = json
                .get("thumbnail")
                .and_then(|o| o.get("source"))
                .and_then(|v| v.as_str())
            {
                if is_good_photo_url(t) {
                    if let Some(pos) = t.rfind('/') {
                        let (prefix, fname) = t.split_at(pos + 1);
                        if let Some(px_pos) = fname.find("px-") {
                            urls.push(format!("{}1280px-{}", prefix, &fname[px_pos + 3..]));
                        }
                    } else {
                        urls.push(t.to_string());
                    }
                }
            }
            if let Some(src) = json
                .get("originalimage")
                .and_then(|o| o.get("source"))
                .and_then(|v| v.as_str())
            {
                if is_good_photo_url(src) {
                    urls.push(src.to_string());
                }
            }
        }

        // Also pull gallery images embedded on the Wikipedia artist page
        let media_url = format!(
            "https://{}.wikipedia.org/api/rest_v1/page/media-list/{}",
            lang, title
        );
        if let Some(mjson) = curl_json(&media_url, saw_online) {
            if let Some(items) = mjson.get("items").and_then(|v| v.as_array()) {
                for item in items {
                    if item.get("type").and_then(|v| v.as_str()) != Some("image") {
                        continue;
                    }
                    if let Some(srcset) = item.get("srcset").and_then(|v| v.as_array()) {
                        // Pick highest-res thumbnail in srcset
                        if let Some(best) = srcset.last().and_then(|e| e.get("src")).and_then(|v| v.as_str()) {
                            let full = if best.starts_with("//") {
                                format!("https:{}", best)
                            } else {
                                best.to_string()
                            };
                            if is_good_photo_url(&full) {
                                urls.push(full);
                            }
                        }
                    }
                    if urls.len() >= MAX_GALLERY_PHOTOS {
                        break;
                    }
                }
            }
        }

        if urls.len() >= 12 {
            break;
        }
    }
    urls
}

fn fetch_from_theaudiodb(artist: &str, saw_online: &mut bool) -> Vec<String> {
    let mut urls = Vec::new();
    let q = percent_encode(artist);
    let url = format!("https://www.theaudiodb.com/api/v1/json/2/search.php?s={}", q);
    let Some(json) = curl_json(&url, saw_online) else {
        return urls;
    };
    let Some(first) = json.get("artists").and_then(|v| v.as_array()).and_then(|a| a.first()) else {
        return urls;
    };
    for field in [
        "strArtistFanart",
        "strArtistFanart2",
        "strArtistFanart3",
        "strArtistFanart4",
        "strArtistWideThumb",
        "strArtistThumb",
    ] {
        if let Some(u) = first.get(field).and_then(|v| v.as_str()) {
            let trimmed = u.trim();
            if !trimmed.is_empty() && is_good_photo_url(trimmed) {
                urls.push(trimmed.to_string());
            }
        }
    }
    urls
}

fn fetch_from_wikimedia_commons_query(query: &str, limit: usize, saw_online: &mut bool) -> Vec<String> {
    let mut urls = Vec::new();
    let q = percent_encode(query);
    let url = format!(
        "https://commons.wikimedia.org/w/api.php?action=query&generator=search&gsrnamespace=6&gsrsearch={}&gsrlimit={}&prop=imageinfo&iiprop=url|mime|size&iiurlwidth=1280&format=json",
        q, limit
    );
    let Some(json) = curl_json(&url, saw_online) else {
        return urls;
    };
    let Some(pages) = json
        .get("query")
        .and_then(|q| q.get("pages"))
        .and_then(|p| p.as_object())
    else {
        return urls;
    };

    for page in pages.values() {
        let Some(info) = page
            .get("imageinfo")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
        else {
            continue;
        };
        let mime = info.get("mime").and_then(|v| v.as_str()).unwrap_or("");
        if !matches!(mime, "image/jpeg" | "image/png" | "image/webp") {
            continue;
        }
        let width = info.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
        let height = info.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
        if width < 550 || height < 350 {
            continue;
        }
        let chosen = info
            .get("thumburl")
            .and_then(|v| v.as_str())
            .or_else(|| info.get("url").and_then(|v| v.as_str()))
            .unwrap_or("");
        if is_good_photo_url(chosen) {
            urls.push(chosen.to_string());
        }
    }
    urls
}

fn fetch_from_wikimedia_commons(artist: &str, saw_online: &mut bool) -> Vec<String> {
    let mut urls = fetch_from_wikimedia_commons_query(&format!("\"{}\"", artist), 30, saw_online);
    if urls.len() < 14 {
        let live = fetch_from_wikimedia_commons_query(
            &format!("\"{}\" concert OR live OR stage", artist),
            18,
            saw_online,
        );
        urls.extend(live);
    }
    urls
}

fn fetch_from_deezer(artist: &str, saw_online: &mut bool) -> Option<String> {
    let q = percent_encode(artist);
    let url = format!("https://api.deezer.com/search/artist?q={}&limit=1", q);
    let json = curl_json(&url, saw_online)?;
    let first = json.get("data")?.as_array()?.first()?;
    for field in ["picture_xl", "picture_big", "picture_medium"] {
        if let Some(pic) = first.get(field).and_then(|v| v.as_str()) {
            if !pic.is_empty() && !pic.contains("/images/artist//") {
                return Some(pic.to_string());
            }
        }
    }
    None
}

fn fetch_from_musicbrainz_wikidata(artist: &str, saw_online: &mut bool) -> Option<String> {
    let q = percent_encode(&format!("artist:\"{}\"", artist));
    let search_url = format!(
        "https://musicbrainz.org/ws/2/artist/?query={}&fmt=json&limit=2",
        q
    );
    let data = curl_json(&search_url, saw_online)?;
    let mbid = data.get("artists")?.as_array()?.first()?.get("id")?.as_str()?;

    let rel_url = format!(
        "https://musicbrainz.org/ws/2/artist/{}?inc=url-rels&fmt=json",
        mbid
    );
    let detail = curl_json(&rel_url, saw_online)?;
    let rels = detail.get("relations")?.as_array()?;

    let mut wikidata_id: Option<String> = None;
    for rel in rels {
        let rtype = rel.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let res = rel
            .get("url")
            .and_then(|u| u.get("resource"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if rtype == "image" && is_good_photo_url(res) {
            return Some(res.to_string());
        }
        if rtype == "wikidata" {
            if let Some(qid) = res.rsplit('/').next() {
                if qid.starts_with('Q') {
                    wikidata_id = Some(qid.to_string());
                }
            }
        }
    }

    let qid = wikidata_id?;
    let wd_url = format!(
        "https://www.wikidata.org/wiki/Special:EntityData/{}.json",
        qid
    );
    let wd = curl_json(&wd_url, saw_online)?;
    let file_name = wd
        .get("entities")?
        .get(&qid)?
        .get("claims")?
        .get("P18")?
        .as_array()?
        .first()?
        .get("mainsnak")?
        .get("datavalue")?
        .get("value")?
        .as_str()?;

    let encoded = percent_encode(&file_name.replace(' ', "_"));
    Some(format!(
        "https://commons.wikimedia.org/wiki/Special:FilePath/{}?width=1280",
        encoded
    ))
}

/// Streams up to 8 high-resolution artist photos to `on_photo(path, is_artist_photo)`.
/// Runs on a background worker thread; photo #1 arrives first for instant display while
/// photos #2..#8 populate the live Ken Burns gallery.
pub fn resolve_artist_gallery<F>(
    artist_raw: &str,
    song_path: Option<&Path>,
    cover_fallback: Option<&Path>,
    mut on_photo: F,
) where
    F: FnMut(PathBuf, bool),
{
    // 1. Local artist images in track / artist folder
    let local = find_local_artist_photos(song_path);
    if !local.is_empty() {
        for p in local {
            on_photo(p, true);
        }
        return;
    }

    let artist = primary_artist(artist_raw);
    let lower = artist.to_ascii_lowercase();
    let usable_artist = !artist.is_empty()
        && !matches!(
            lower.as_str(),
            "unknown artist" | "various artists" | "unknown" | "невідомий виконавець"
        );

    if usable_artist {
        let base_dir = cache_dir();
        let hash = artist_hash(&artist);
        let gallery_dir = base_dir.join(&hash);
        let _ = fs::create_dir_all(&gallery_dir);

        // Migrate legacy single-file cache if present
        let legacy = base_dir.join(format!("{}.img", hash));
        let slot0 = gallery_dir.join("0.img");
        if legacy.is_file() && !slot0.is_file() {
            let _ = fs::rename(&legacy, &slot0);
        }

        // Emit any already-cached gallery photos immediately (zero latency, works offline!)
        let mut cached_count = 0usize;
        for i in 0..MAX_GALLERY_PHOTOS {
            let p = gallery_dir.join(format!("{}.img", i));
            if p.is_file() {
                on_photo(p, true);
                cached_count += 1;
            }
        }

        // If we already have >= 14 cached photos, gallery is rich and complete!
        if cached_count >= 14 {
            return;
        }

        let done_marker = gallery_dir.join(".fetched-v2");
        let recently_fetched = fs::metadata(&done_marker)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .map(|age| age < Duration::from_secs(MISS_TTL_SECS))
            .unwrap_or(false);

        if !recently_fetched {
            debug!("Fetching up to {} artist gallery photos for '{}'", MAX_GALLERY_PHOTOS, artist);
            let mut saw_online = false;
            let mut seen_urls: HashSet<String> = HashSet::new();
            let mut candidates: Vec<String> = Vec::new();
            let push_unique = |u: String, seen: &mut HashSet<String>, out: &mut Vec<String>| {
                if seen.insert(u.clone()) {
                    out.push(u);
                }
            };

            for u in fetch_from_theaudiodb(&artist, &mut saw_online) {
                push_unique(u, &mut seen_urls, &mut candidates);
            }
            for u in fetch_from_wikipedia(&artist, &mut saw_online) {
                push_unique(u, &mut seen_urls, &mut candidates);
            }
            for u in fetch_from_wikimedia_commons(&artist, &mut saw_online) {
                push_unique(u, &mut seen_urls, &mut candidates);
            }
            if let Some(u) = fetch_from_deezer(&artist, &mut saw_online) {
                push_unique(u, &mut seen_urls, &mut candidates);
            }
            if candidates.len() < 14 {
                if let Some(u) = fetch_from_musicbrainz_wikidata(&artist, &mut saw_online) {
                    push_unique(u, &mut seen_urls, &mut candidates);
                }
            }

            let mut slot = cached_count;
            for img_url in candidates {
                if slot >= MAX_GALLERY_PHOTOS {
                    break;
                }
                let dest = gallery_dir.join(format!("{}.img", slot));
                if curl_download(&img_url, &dest) {
                    on_photo(dest, true);
                    slot += 1;
                }
            }

            if saw_online {
                let _ = fs::write(&done_marker, b"ok");
            }
            if slot > 0 {
                return;
            }
        } else if cached_count > 0 {
            return;
        }
    }

    // 6. Graceful offline fallback: subtle blurred album cover
    if let Some(p) = cover_fallback.filter(|p| p.is_file()) {
        on_photo(p.to_path_buf(), false);
    }
}
