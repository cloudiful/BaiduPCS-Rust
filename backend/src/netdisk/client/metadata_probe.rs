use super::{lookup_parent, NetdiskClient, LOOKUP_MAX_PAGES, LOOKUP_PAGE_SIZE};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase", try_from = "String")]
enum Source {
    #[default]
    Xpan,
    Web,
}

impl TryFrom<String> for Source {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "xpan" => Ok(Self::Xpan),
            "web" => Ok(Self::Web),
            _ => Err("invalid metadata source"),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeRequest {
    paths: Vec<String>,
    pub(crate) uid: Option<u64>,
    #[serde(default)]
    source: Source,
}

impl ProbeRequest {
    pub(crate) fn is_valid(&self) -> bool {
        let mut seen = HashSet::new();
        self.uid != Some(0)
            && (1..=100).contains(&self.paths.len())
            && (self.source != Source::Web || self.paths.len() == 1)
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
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<Source>,
}

fn compare(
    listed: Vec<Record>,
    records: Vec<Record>,
    source: Source,
) -> Result<Vec<ProbeResult>, String> {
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
                source: (source == Source::Web).then_some(source),
            })
        })
        .collect()
}

#[derive(Clone, Copy)]
enum Stage {
    List,
    Filemetas(Source),
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Filemetas(_) => "filemetas",
        }
    }
}

fn parse_response(stage: Stage, body: &[u8]) -> Result<Vec<Record>, String> {
    #[derive(Deserialize)]
    struct Status {
        errno: i64,
    }
    #[derive(Deserialize)]
    struct Data {
        list: Vec<Record>,
    }
    #[derive(Deserialize)]
    struct WebData {
        info: Vec<Record>,
    }
    let name = stage.name();
    let invalid = |_| format!("{name}: malformed response");
    let status: Status = serde_json::from_slice(body).map_err(invalid)?;
    if status.errno != 0 {
        return Err(format!("{name}: errno={}", status.errno));
    }
    let records = match stage {
        Stage::Filemetas(Source::Web) => {
            serde_json::from_slice::<WebData>(body)
                .map_err(invalid)?
                .info
        }
        Stage::List | Stage::Filemetas(Source::Xpan) => {
            serde_json::from_slice::<Data>(body).map_err(invalid)?.list
        }
    };
    for item in &records {
        if item.status.errno != 0 {
            return Err(format!("{name}: item errno={}", item.status.errno));
        }
    }
    Ok(records)
}

async fn fetch(operation: Stage, request: reqwest::RequestBuilder) -> Result<Vec<Record>, String> {
    let stage = operation.name();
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
    parse_response(operation, &body)
}

fn web_query(client: &reqwest::Client, path: &str) -> Result<reqwest::RequestBuilder, String> {
    let target = serde_json::to_string(&[path]).map_err(|_| "probe: invalid target")?;
    Ok(client.get("https://pan.baidu.com/api/filemetas").query(&[
        ("target", target.as_str()),
        ("dlink", "0"),
        ("web", "5"),
        ("origin", "dlna"),
    ]))
}

impl NetdiskClient {
    pub(crate) async fn probe_metadata(
        &self,
        request: &ProbeRequest,
    ) -> Result<Vec<ProbeResult>, String> {
        let result = self.probe_metadata_inner(request).await;
        match request.source {
            Source::Xpan => result,
            Source::Web => result.map_err(|message| format!("web {message}")),
        }
    }

    async fn probe_metadata_inner(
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
                let items = fetch(Stage::List, query).await?;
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
        let query = match request.source {
            Source::Xpan => {
                let fsids = serde_json::to_string(&ids).map_err(|_| "probe: invalid IDs")?;
                client
                    .get("https://pan.baidu.com/rest/2.0/xpan/multimedia")
                    .query(&[
                        ("method", "filemetas"),
                        ("fsids", fsids.as_str()),
                        ("dlink", "0"),
                    ])
                    .header("User-Agent", &self.mobile_user_agent)
            }
            Source::Web => {
                web_query(&client, &request.paths[0])?.header("User-Agent", &self.web_user_agent)
            }
        }
        .header("Cookie", self.bduss_cookie_header());
        let records = fetch(Stage::Filemetas(request.source), query).await?;
        compare(listed, records, request.source)
    }
}
