//! Opt-in KingMods catalog provider.
//!
//! Unlike SiloAPI, this deliberately has no global indexer. A search fetches one
//! server-rendered result page and stores only those records in the user's SQLite
//! database. Detail/update refreshes are limited to records already discovered by
//! that user. If KingMods is unreachable, stale cached results remain usable.

use rusqlite::{params, Connection, OptionalExtension, Row};
use scraper::{ElementRef, Html, Selector};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::siloapi::{BrowseMod, ModSource};

const BASE: &str = "https://www.kingmods.net";
const UA: &str = "Silo-FS25-Mod-Manager";
const SEARCH_TTL_SECONDS: i64 = 6 * 60 * 60;

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub enabled: bool,
    pub cached_mods: u64,
}

#[derive(Debug, Clone)]
struct CachedMod {
    id: i64,
    tech_name: Option<String>,
    title: String,
    author: Option<String>,
    description: Option<String>,
    image_url: Option<String>,
    latest_version: Option<String>,
    page_url: String,
    download_page_url: Option<String>,
    downloads: Option<i64>,
    rating: Option<f64>,
    published_at: Option<String>,
    cached_at: i64,
}

impl CachedMod {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            tech_name: row.get(1)?,
            title: row.get(2)?,
            author: row.get(3)?,
            description: row.get(4)?,
            image_url: row.get(5)?,
            latest_version: row.get(6)?,
            page_url: row.get(7)?,
            download_page_url: row.get(8)?,
            downloads: row.get(9)?,
            rating: row.get(10)?,
            published_at: row.get(11)?,
            cached_at: row.get(12)?,
        })
    }

    fn browse_mod(&self) -> BrowseMod {
        BrowseMod {
            id: format!("kingmods:{}", self.id),
            tech_name: self.tech_name.clone(),
            title: self.title.clone(),
            author: self.author.clone(),
            category: None,
            description: self.description.clone(),
            description_full: self.description.clone(),
            changelog: None,
            image_url: self.image_url.clone(),
            latest_version: self.latest_version.clone(),
            trust_score: None,
            verified: None,
            archive_sha256: None,
            manifest_hash: None,
            updated_at: self.published_at.clone(),
            downloads: self.downloads,
            rating: self.rating,
            rating_count: None,
            popularity: None,
            sources: vec![ModSource {
                source: "kingmods".to_string(),
                source_url: self.page_url.clone(),
                version: self.latest_version.clone(),
                // KingMods commonly links to third-party gated hosts. Silo opens the
                // listing and never bypasses those hosts' download flow.
                installable: false,
                download_url: None,
                downloads: self.downloads,
                rating: self.rating,
                stars: None,
            }],
            page_url: Some(self.page_url.clone()),
            tags: Vec::new(),
            year_from: None,
            year_to: None,
        }
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn status(conn: &Connection) -> Status {
    let enabled = crate::db::get_app_setting(conn, "kingmods_enabled").as_deref() == Some("1");
    let cached_mods = conn
        .query_row("SELECT COUNT(*) FROM kingmods_mod", [], |row| row.get(0))
        .unwrap_or(0);
    Status {
        enabled,
        cached_mods,
    }
}

pub fn set_enabled(conn: &Connection, enabled: bool) -> Result<(), String> {
    crate::db::set_app_setting(
        conn,
        "kingmods_enabled",
        if enabled { Some("1") } else { None },
    )
}

pub fn clear_cache(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "DELETE FROM kingmods_search;
         DELETE FROM kingmods_query;
         DELETE FROM kingmods_mod;",
    )
    .map_err(|e| e.to_string())
}

fn cache_key(query: &str) -> String {
    query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Search KingMods when enabled. One query fetches at most one result page. A fresh
/// local query is returned without network access; a failed refresh falls back to stale data.
pub fn search(conn: &mut Connection, query: &str) -> Result<Vec<BrowseMod>, String> {
    if !status(conn).enabled || query.trim().is_empty() {
        return Ok(Vec::new());
    }
    let key = cache_key(query);
    let fetched_at: Option<i64> = conn
        .query_row(
            "SELECT fetched_at FROM kingmods_query WHERE query = ?1",
            [&key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;

    if fetched_at.is_some_and(|t| now() - t < SEARCH_TTL_SECONDS) {
        return load_query(conn, &key).map(to_browse);
    }

    match fetch_search(query) {
        Ok(mods) => {
            store_search(conn, &key, &mods)?;
            Ok(mods.into_iter().map(|m| m.browse_mod()).collect())
        }
        Err(network_error) => {
            let stale = load_query(conn, &key)?;
            if stale.is_empty() {
                Err(network_error)
            } else {
                Ok(to_browse(stale))
            }
        }
    }
}

pub fn detail(conn: &mut Connection, id: &str) -> Result<BrowseMod, String> {
    let id = parse_local_id(id)?;
    let cached = load_one(conn, id)?
        .ok_or_else(|| "That KingMods record is no longer in the local cache".to_string())?;
    match fetch_detail(&cached.page_url, Some(cached.clone())) {
        Ok(fresh) => {
            upsert(conn, &fresh)?;
            Ok(fresh.browse_mod())
        }
        Err(_) => Ok(cached.browse_mod()),
    }
}

/// Refresh only already-discovered records that map to installed technical names.
/// This is intentionally bounded by the local cache, never by the remote catalog size.
pub fn updates_for(conn: &mut Connection, tech_names: &[String]) -> Result<Vec<BrowseMod>, String> {
    if !status(conn).enabled {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for tech_name in tech_names {
        let cached = load_by_tech_name(conn, tech_name)?;
        for item in cached {
            let fresh = fetch_detail(&item.page_url, Some(item.clone())).unwrap_or(item);
            upsert(conn, &fresh)?;
            out.push(fresh.browse_mod());
        }
    }
    Ok(out)
}

fn parse_local_id(id: &str) -> Result<i64, String> {
    id.strip_prefix("kingmods:")
        .unwrap_or(id)
        .parse()
        .map_err(|_| "Invalid local KingMods id".to_string())
}

fn load_query(conn: &Connection, query: &str) -> Result<Vec<CachedMod>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT m.id, m.tech_name, m.title, m.author, m.description, m.image_url,
                    m.latest_version, m.page_url, m.download_page_url, m.downloads,
                    m.rating, m.published_at, m.cached_at
             FROM kingmods_search s
             JOIN kingmods_mod m ON m.id = s.mod_id
             WHERE s.query = ?1
             ORDER BY s.ordinal",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([query], CachedMod::from_row)
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

fn load_one(conn: &Connection, id: i64) -> Result<Option<CachedMod>, String> {
    conn.query_row(
        "SELECT id, tech_name, title, author, description, image_url, latest_version,
                page_url, download_page_url, downloads, rating, published_at, cached_at
         FROM kingmods_mod WHERE id = ?1",
        [id],
        CachedMod::from_row,
    )
    .optional()
    .map_err(|e| e.to_string())
}

fn load_by_tech_name(conn: &Connection, tech_name: &str) -> Result<Vec<CachedMod>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, tech_name, title, author, description, image_url, latest_version,
                    page_url, download_page_url, downloads, rating, published_at, cached_at
             FROM kingmods_mod WHERE tech_name = ?1 COLLATE NOCASE",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([tech_name], CachedMod::from_row)
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}

fn to_browse(mods: Vec<CachedMod>) -> Vec<BrowseMod> {
    mods.into_iter().map(|m| m.browse_mod()).collect()
}

fn store_search(conn: &mut Connection, query: &str, mods: &[CachedMod]) -> Result<(), String> {
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM kingmods_search WHERE query = ?1", [query])
        .map_err(|e| e.to_string())?;
    for (ordinal, item) in mods.iter().enumerate() {
        upsert(&tx, item)?;
        tx.execute(
            "INSERT INTO kingmods_search(query, mod_id, ordinal, fetched_at)
             VALUES(?1, ?2, ?3, ?4)",
            params![query, item.id, ordinal as i64, now()],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.execute(
        "INSERT INTO kingmods_query(query, fetched_at) VALUES(?1, ?2)
         ON CONFLICT(query) DO UPDATE SET fetched_at = excluded.fetched_at",
        params![query, now()],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())
}

fn upsert(conn: &Connection, item: &CachedMod) -> Result<(), String> {
    conn.execute(
        "INSERT INTO kingmods_mod(
             id, tech_name, title, author, description, image_url, latest_version,
             page_url, download_page_url, downloads, rating, published_at, cached_at
         ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(id) DO UPDATE SET
             tech_name = COALESCE(excluded.tech_name, kingmods_mod.tech_name),
             title = excluded.title,
             author = COALESCE(excluded.author, kingmods_mod.author),
             description = COALESCE(excluded.description, kingmods_mod.description),
             image_url = COALESCE(excluded.image_url, kingmods_mod.image_url),
             latest_version = COALESCE(excluded.latest_version, kingmods_mod.latest_version),
             page_url = excluded.page_url,
             download_page_url = COALESCE(excluded.download_page_url, kingmods_mod.download_page_url),
             downloads = COALESCE(excluded.downloads, kingmods_mod.downloads),
             rating = COALESCE(excluded.rating, kingmods_mod.rating),
             published_at = COALESCE(excluded.published_at, kingmods_mod.published_at),
             cached_at = excluded.cached_at",
        params![
            item.id,
            item.tech_name,
            item.title,
            item.author,
            item.description,
            item.image_url,
            item.latest_version,
            item.page_url,
            item.download_page_url,
            item.downloads,
            item.rating,
            item.published_at,
            item.cached_at,
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn get_html(url: &str) -> Result<String, String> {
    crate::net::validate_outbound_url(url, false)?;
    ureq::get(url)
        .set("User-Agent", UA)
        .set("Accept", "text/html,application/xhtml+xml")
        .call()
        .map_err(|e| format!("Could not reach KingMods: {e}"))?
        .into_string()
        .map_err(|e| e.to_string())
}

fn fetch_search(query: &str) -> Result<Vec<CachedMod>, String> {
    let mut url = url::Url::parse(&format!("{BASE}/en/search")).map_err(|e| e.to_string())?;
    url.query_pairs_mut().append_pair("q", query.trim());
    parse_search(&get_html(url.as_str())?)
}

fn parse_search(html: &str) -> Result<Vec<CachedMod>, String> {
    let doc = Html::parse_document(html);
    let row_sel = selector("li.flex")?;
    let mod_link_sel = selector("a[href*='/en/fs25/mods/'][title]")?;
    let image_sel = selector("img[src]")?;
    let profile_sel = selector("a[href*='/en/profile/'][title]")?;
    let time_sel = selector("time[datetime]")?;
    let labelled_sel = selector("[aria-label]")?;
    let mut found = Vec::new();

    for row in doc.select(&row_sel) {
        let Some(link) = row.select(&mod_link_sel).next() else {
            continue;
        };
        let Some(page_url) = link.value().attr("href").map(str::to_string) else {
            continue;
        };
        let Some(id) = id_from_page_url(&page_url) else {
            continue;
        };
        if found.iter().any(|m: &CachedMod| m.id == id) {
            continue;
        }
        let title = link
            .value()
            .attr("title")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Untitled mod")
            .to_string();
        let image_url = row
            .select(&image_sel)
            .find_map(|img| img.value().attr("src"))
            .map(str::to_string);
        let author = row
            .select(&profile_sel)
            .find_map(|a| a.value().attr("title"))
            .map(str::to_string);
        let published_at = row
            .select(&time_sel)
            .find_map(|t| t.value().attr("datetime"))
            .map(str::to_string);
        let labels: Vec<&str> = row
            .select(&labelled_sel)
            .filter_map(|el| el.value().attr("aria-label"))
            .collect();
        let downloads = labels
            .iter()
            .find(|s| s.to_ascii_lowercase().contains("download"))
            .and_then(|s| parse_integer(s));
        let rating = labels
            .iter()
            .find(|s| s.to_ascii_lowercase().contains("star"))
            .and_then(|s| parse_decimal(s));

        found.push(CachedMod {
            id,
            tech_name: None,
            title,
            author,
            description: None,
            image_url,
            latest_version: None,
            page_url,
            download_page_url: None,
            downloads,
            rating,
            published_at,
            cached_at: now(),
        });
    }
    Ok(found)
}

fn fetch_detail(page_url: &str, fallback: Option<CachedMod>) -> Result<CachedMod, String> {
    validate_kingmods_page(page_url)?;
    parse_detail(page_url, &get_html(page_url)?, fallback)
}

fn parse_detail(
    page_url: &str,
    html: &str,
    fallback: Option<CachedMod>,
) -> Result<CachedMod, String> {
    let doc = Html::parse_document(html);
    let og = |property: &str| -> Option<String> {
        let sel = Selector::parse(&format!("meta[property='{property}']")).ok()?;
        doc.select(&sel)
            .next()?
            .value()
            .attr("content")
            .map(str::to_string)
    };
    let id = id_from_page_url(page_url).ok_or_else(|| "Invalid KingMods page URL".to_string())?;
    let download_sel = selector("a[href]")?;
    let profile_sel = selector("a[href*='/en/profile/'][title]")?;
    let (download_page_url, latest_version) = doc
        .select(&download_sel)
        .find_map(|a| {
            let text = text_of(a);
            let version = text
                .trim()
                .strip_prefix("Download V")?
                .split_whitespace()
                .next()?;
            let href = a.value().attr("href")?;
            Some((href.to_string(), version.to_string()))
        })
        .map(|(u, v)| (Some(u), Some(v)))
        .unwrap_or((None, None));
    let tech_name = download_page_url
        .as_deref()
        .and_then(tech_name_from_download);

    let mut item = fallback.unwrap_or(CachedMod {
        id,
        tech_name: None,
        title: "Untitled mod".to_string(),
        author: None,
        description: None,
        image_url: None,
        latest_version: None,
        page_url: page_url.to_string(),
        download_page_url: None,
        downloads: None,
        rating: None,
        published_at: None,
        cached_at: now(),
    });
    item.id = id;
    item.page_url = page_url.to_string();
    item.tech_name = tech_name.or(item.tech_name);
    item.download_page_url = download_page_url.or(item.download_page_url);
    item.latest_version = latest_version.or(item.latest_version);
    item.image_url = og("og:image").or(item.image_url);
    item.description = og("og:description").or(item.description);
    if let Some(title) = og("og:title") {
        item.title = title
            .strip_suffix(" FS25 - KingMods")
            .unwrap_or(&title)
            .to_string();
    }
    item.author = doc
        .select(&profile_sel)
        .find_map(|a| a.value().attr("title"))
        .map(str::to_string)
        .or(item.author);
    item.cached_at = now();
    Ok(item)
}

fn selector(value: &str) -> Result<Selector, String> {
    Selector::parse(value).map_err(|_| format!("Invalid KingMods parser selector: {value}"))
}

fn text_of(el: ElementRef<'_>) -> String {
    el.text().collect::<Vec<_>>().join(" ")
}

fn validate_kingmods_page(value: &str) -> Result<(), String> {
    let url = url::Url::parse(value).map_err(|_| "Invalid KingMods page URL".to_string())?;
    if url.scheme() != "https"
        || url.host_str() != Some("www.kingmods.net")
        || !url.path().starts_with("/en/fs25/mods/")
    {
        return Err("Refusing a non-KingMods detail URL".to_string());
    }
    Ok(())
}

fn id_from_page_url(value: &str) -> Option<i64> {
    let url = url::Url::parse(value).ok()?;
    if url.host_str()? != "www.kingmods.net" {
        return None;
    }
    let segments: Vec<_> = url.path_segments()?.collect();
    let position = segments.iter().position(|segment| *segment == "mods")?;
    segments.get(position + 1)?.parse().ok()
}

fn tech_name_from_download(value: &str) -> Option<String> {
    let url = url::Url::parse(value).ok()?;
    let name = url.path_segments()?.next_back()?;
    let name = name.strip_suffix(".html").unwrap_or(name);
    let name = name.strip_suffix(".zip").unwrap_or(name);
    if name.starts_with("FS25_") {
        Some(name.to_string())
    } else {
        None
    }
}

fn parse_integer(value: &str) -> Option<i64> {
    let digits: String = value.chars().filter(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn parse_decimal(value: &str) -> Option<f64> {
    value
        .split_whitespace()
        .find_map(|part| part.replace(',', ".").parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_search_cards_without_profile_results() {
        let html = r#"
          <ul>
            <li class="flex card">
              <a href="https://www.kingmods.net/en/fs25/mods/79740/visual-mud-tracks" title="Visual Mud Tracks">
                <img src="https://www.kingmods.net/uploads/example.jpg">
              </a>
              <time datetime="2026-08-27T07:09:24Z"></time>
              <div aria-label="52 530 downloads"></div>
              <div aria-label="4.3 stars"></div>
              <a href="https://www.kingmods.net/en/profile/author" title="The Author"></a>
            </li>
            <li class="flex"><a href="https://www.kingmods.net/en/profile/author" title="The Author"></a></li>
          </ul>"#;
        let parsed = parse_search(html).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, 79740);
        assert_eq!(parsed[0].downloads, Some(52_530));
        assert_eq!(parsed[0].rating, Some(4.3));
    }

    #[test]
    fn parses_detail_version_and_technical_name() {
        let html = r#"
          <meta property="og:title" content="Visual Mud Tracks FS25 - KingMods">
          <meta property="og:description" content="Description">
          <meta property="og:image" content="https://www.kingmods.net/uploads/example.jpg">
          <a href="https://sharemods.com/key/FS25_VisualMudTracks.zip.html">
            Download V1.4.0.6 <span>(sharemods.com)</span>
          </a>
          <a href="https://www.kingmods.net/en/profile/author" title="The Author"></a>"#;
        let parsed = parse_detail(
            "https://www.kingmods.net/en/fs25/mods/79740/visual-mud-tracks",
            html,
            None,
        )
        .unwrap();
        assert_eq!(parsed.title, "Visual Mud Tracks");
        assert_eq!(parsed.latest_version.as_deref(), Some("1.4.0.6"));
        assert_eq!(parsed.tech_name.as_deref(), Some("FS25_VisualMudTracks"));
    }
}
