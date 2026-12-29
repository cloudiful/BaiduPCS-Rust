use super::{lookup_parent, NetdiskClient, LOOKUP_MAX_PAGES, LOOKUP_PAGE_SIZE};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeRequest {
    paths: Vec<String>,
    pub(crate) uid: Option<u64>,
}

impl ProbeRequest {
    pub(crate) fn is_valid(&self) -> bool {
        let mut seen = HashSet::new();
        self.uid != Some(0)
            && (1..=100).contains(&self.paths.len())
            && self.paths.iter().all(|path| {
                path.len() <= 4096
                    && path.starts_with('/')
                    && !path.contains('\\')
                    && !path.chars().any(char::is_control)
                    && path[1..].split('/').all(|s| !matches!(s, "" | "." | ".."))
                    && seen.insert(path)
            })
    }
}

#[derive(Deserialize)]
struct Record {
    fs_id: u64,
    path: String,
    size: u64,
    isdir: u8,
    md5: Option<String>,
    #[serde(flatten)]
    status: ItemStatus,
}

#[derive(Deserialize)]
struct ItemStatus {
    #[serde(default)]
    errno: i64,
}

#[derive(Serialize)]
#[serde(tag = "status", content = "md5", rename_all = "snake_case")]
enum Checksum {
    Missing,
    Unsupported,
    Standard(String),
}

impl From<Option<String>> for Checksum {
    fn from(value: Option<String>) -> Self {
        match value {
            None => Self::Missing,
            Some(s) if s.is_empty() => Self::Missing,
            Some(s) if s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()) => {
                Self::Standard(s.to_ascii_lowercase())
            }
            Some(_) => Self::Unsupported,
        }
    }
}

#[derive(Serialize)]
pub struct ProbeResult {
    path: String,
    size: u64,
    list: Checksum,
    filemetas: Checksum,
    comparison: &'static str,
}

fn compare(listed: Vec<Record>, records: Vec<Record>) -> Result<Vec<ProbeResult>, String> {
    let mut by_id = HashMap::new();
    for record in records {
        if record.fs_id == 0 || record.isdir != 0 || by_id.insert(record.fs_id, record).is_some() {
            return Err("filemetas: invalid or duplicate file".into());
        }
    }
    if by_id.len() != listed.len() {
        return Err("filemetas: unexpected record count".into());
    }
    listed
        .into_iter()
        .map(|item| {
            let record = by_id.remove(&item.fs_id).ok_or("filemetas: missing file")?;
            if item.path != record.path || item.size != record.size {
                return Err("filemetas: path or size mismatch".into());
            }
            let list = Checksum::from(item.md5);
            let filemetas = Checksum::from(record.md5);
            let comparison = match (&list, &filemetas) {
                (Checksum::Standard(a), Checksum::Standard(b)) if a == b => "equal",
                (Checksum::Standard(_), Checksum::Standard(_)) => "conflict",
                _ => "unavailable",
            };
            Ok(ProbeResult {
                path: item.path,
                size: item.size,
                list,
                filemetas,
                comparison,
            })
        })
        .collect()
}

fn parse_response(stage: &str, body: &[u8]) -> Result<Vec<Record>, String> {
    #[derive(Deserialize)]
    struct Status {
        errno: i64,
    }
    #[derive(Deserialize)]
    struct Data {
        list: Vec<Record>,
    }
    let invalid = |_| format!("{stage}: malformed response");
    let status: Status = serde_json::from_slice(body).map_err(invalid)?;
    if status.errno != 0 {
        return Err(format!("{stage}: errno={}", status.errno));
    }
    let data: Data = serde_json::from_slice(body).map_err(invalid)?;
    for item in &data.list {
        if item.status.errno != 0 {
            return Err(format!("{stage}: item errno={}", item.status.errno));
        }
    }
    Ok(data.list)
}

async fn fetch(stage: &str, request: reqwest::RequestBuilder) -> Result<Vec<Record>, String> {
    let mut response = request
        .send()
        .await
        .map_err(|_| format!("{stage}: request failed"))?;
    if !response.status().is_success() {
        return Err(format!("{stage}: HTTP {}", response.status().as_u16()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| format!("{stage}: read failed"))?
    {
        if body.len() + chunk.len() > 8 * 1024 * 1024 {
            return Err(format!("{stage}: response too large"));
        }
        body.extend_from_slice(&chunk);
    }
    parse_response(stage, &body)
}

impl NetdiskClient {
    pub(crate) async fn probe_metadata(
        &self,
        request: &ProbeRequest,
    ) -> Result<Vec<ProbeResult>, String> {
        let client = self
            .build_temp_client_with_proxy()
            .map_err(|_| "probe: client unavailable")?;
        let mut groups: HashMap<&str, HashSet<&str>> = HashMap::new();
        for path in &request.paths {
            groups.entry(lookup_parent(path)).or_default().insert(path);
        }
        let mut found = HashMap::new();
        let mut ids = HashSet::new();
        let mut pages = 0;
        for (parent, paths) in groups {
            for page in 1.. {
                pages += 1;
                if pages > LOOKUP_MAX_PAGES {
                    return Err("list: page limit exceeded".into());
                }
                let query = self.list_request(&client, parent, page, LOOKUP_PAGE_SIZE, "name", "0");
                let items = fetch("list", query).await?;
                let count = items.len();
                if count > LOOKUP_PAGE_SIZE as usize {
                    return Err("list: invalid page size".into());
                }
                for item in items {
                    if let Some(&path) = paths.get(item.path.as_str()) {
                        if item.isdir != 0
                            || item.fs_id == 0
                            || !ids.insert(item.fs_id)
                            || found.insert(path, item).is_some()
                        {
                            return Err("list: invalid or duplicate file".into());
                        }
                    }
                }
                if count < LOOKUP_PAGE_SIZE as usize {
                    break;
                }
            }
        }
        let listed = request
            .paths
            .iter()
            .map(|p| found.remove(p.as_str()).ok_or("list: missing file"))
            .collect::<Result<Vec<_>, _>>()?;
        let fsids = serde_json::to_string(&ids).map_err(|_| "probe: invalid IDs")?;
        let query = client
            .get("https://pan.baidu.com/rest/2.0/xpan/multimedia")
            .query(&[
                ("method", "filemetas"),
                ("fsids", fsids.as_str()),
                ("dlink", "0"),
            ])
            .header("Cookie", self.bduss_cookie_header())
            .header("User-Agent", &self.mobile_user_agent);
        compare(listed, fetch("filemetas", query).await?)
    }
}
