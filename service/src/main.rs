//! hk-refresher — the langyo.xyz container scheduled-data service.
//!
//! One small Rust process runs inside the production container and does two
//! jobs:
//!   1. Supervise static-web-server: spawn it as a child process and die
//!      with it, so the container restart policy covers any crash.
//!   2. Every REFRESH_SECS, fetch the GitHub activity snapshot and atomically
//!      rewrite public/data/github.json.
//!
//! Two data paths, chosen by whether a token is present:
//!
//!   all (GITHUB_TOKEN / GH_TOKEN set) — mirrors scripts/github_stats.py's
//!       "all" path: GraphQL viewer query for the personal profile and the
//!       contribution calendar (including restricted/private contributions)
//!       and the celestia-island organization repositories (public + private
//!       counts, stars, languages, top_repos with the PRI marker).
//!
//!   public (no token) — the anonymous path: REST /users/{user},
//!       /orgs/{org}/repos, the public contributions HTML and
//!       /users/{user}/events/public. scope is "public" and private figures
//!       are 0; the anonymous REST quota is 60/h and one refresh uses about
//!       six requests.
//!
//! Downgrade guard (same spirit as the Python script): when the snapshot on
//! disk is already scope "all", a tokenless run — or an all-scope fetch that
//! failed — will NOT overwrite it with public data, because that would silently
//! drop the private figures. It keeps the existing file and logs why. Set
//! ALLOW_PUBLIC_ONLY=1 to allow the overwrite intentionally.
//!
//! The served HTML shell stays the build-time artifact; pages hydrate the
//! fresh JSON client-side (themes/hikari-zola/static/js/gh-live.js), so
//! visitors only ever talk to langyo.xyz.
//!
//! Failure policy: nothing is written unless the whole fetch succeeds; a
//! failed run keeps the previous snapshot; transient HTTP errors are
//! retried with a short backoff.

use std::collections::BTreeMap;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

const SCHEMA_VERSION: i64 = 4;
const USER: &str = "langyo";
const ORG: &str = "celestia-island";
const API: &str = "https://api.github.com";
const GRAPHQL_URL: &str = "https://api.github.com/graphql";
const CONTRIBUTIONS_URL: &str = "https://github.com/users/langyo/contributions";
const UA_API: &str = "hikari-zola-refresher/1.0 (+https://langyo.xyz)";
const UA_HTML: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
const TIMEOUT_SECS: u64 = 30;
const RETRIES: u64 = 3; // retries after the first attempt, like the Python script
const MAX_REPO_PAGES: usize = 20;
const MAX_EVENT_PAGES: usize = 3;
const TOP_REPOS_LIMIT: usize = 6;
const PUBLIC_TOP_LIMIT: usize = 4;
const PRIVATE_TOP_MIN: usize = 2;
const EVENT_WINDOW_DAYS: i64 = 90;
const MIN_CALENDAR_DAYS: usize = 300;
const RETRYABLE_HTTP: [u16; 7] = [408, 425, 429, 500, 502, 503, 504];

const PROFILE_QUERY: &str = r#"query {
  viewer {
    login
    followers { totalCount }
    following { totalCount }
    createdAt
    contributionsCollection {
      restrictedContributionsCount
      contributionCalendar {
        totalContributions
        weeks { contributionDays { date contributionCount } }
      }
    }
  }
}"#;

const ORG_REPOS_QUERY: &str = r#"query($cursor: String, $org: String!) {
  organization(login: $org) {
    repositories(first: 100, affiliations: [OWNER, COLLABORATOR, ORGANIZATION_MEMBER], after: $cursor) {
      totalCount
      pageInfo { hasNextPage endCursor }
      nodes { name stargazerCount url visibility isPrivate pushedAt primaryLanguage { name } }
    }
  }
}"#;

// ---------------------------------------------------------------------------
// UTC date helpers (no chrono: Hinnant civil-date algorithms only)
// ---------------------------------------------------------------------------

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn iso_date(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{:04}-{:02}-{:02}", y, m, d)
}

fn now_stamp() -> String {
    let secs = now_epoch_secs();
    let rem = secs.rem_euclid(86400);
    format!("{} {:02}:{:02}:{:02}Z", iso_date(secs.div_euclid(86400)), rem / 3600, (rem % 3600) / 60, rem % 60)
}

fn log(msg: &str) {
    eprintln!("{} {}", now_stamp(), msg);
}

fn parse_iso_date(s: &str) -> Option<i64> {
    let y: i64 = s.get(0..4)?.parse().ok()?;
    let m: i64 = s.get(5..7)?.parse().ok()?;
    let d: i64 = s.get(8..10)?.parse().ok()?;
    Some(days_from_civil(y, m, d))
}

fn parse_iso_stamp(s: &str) -> Option<i64> {
    let days = parse_iso_date(s)?;
    let h: i64 = s.get(11..13)?.parse().ok()?;
    let mi: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    Some(days * 86400 + h * 3600 + mi * 60 + sec)
}

fn weekday_mon0(days: i64) -> i64 {
    // 1970-01-01 was a Thursday, hence the +3 shift.
    (days + 3).rem_euclid(7)
}

fn week_start(days: i64) -> i64 {
    // Sunday that starts the calendar week containing the day (Python: day.weekday() Monday=0).
    days - ((weekday_mon0(days) + 1) % 7)
}

// ---------------------------------------------------------------------------
// JSON value helpers
// ---------------------------------------------------------------------------

fn jstr(v: &Value, key: &str) -> String {
    v.get(key).and_then(|x| x.as_str()).unwrap_or_default().to_string()
}

fn jint(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(|x| x.as_i64()).unwrap_or(0)
}

fn jobj(v: &Value, key: &str) -> Value {
    v.get(key).cloned().unwrap_or(Value::Null)
}

fn jarr(v: &Value, key: &str) -> Vec<Value> {
    v.get(key).and_then(|x| x.as_array()).cloned().unwrap_or_default()
}

fn empty_object() -> Value {
    Value::Object(Map::new())
}

// ---------------------------------------------------------------------------
// HTTP with the same retry shape as scripts/github_stats.py
// ---------------------------------------------------------------------------

enum FetchErr {
    Retryable(String),
    Fatal(String),
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(TIMEOUT_SECS))
        .build()
}

fn classify_http(err: ureq::Error, url: &str) -> FetchErr {
    match err {
        ureq::Error::Status(code, _) => {
            let msg = format!("request to {} failed: HTTP {}", url, code);
            if RETRYABLE_HTTP.contains(&code) {
                FetchErr::Retryable(msg)
            } else {
                FetchErr::Fatal(msg)
            }
        }
        other => FetchErr::Retryable(format!("request to {} failed: {}", url, other)),
    }
}

fn with_retries<T, F>(what: &str, mut f: F) -> Result<T, String>
where
    F: FnMut() -> Result<T, FetchErr>,
{
    let mut last = String::from("unknown error");
    for attempt in 0..=RETRIES {
        match f() {
            Ok(v) => return Ok(v),
            Err(FetchErr::Fatal(msg)) => return Err(msg),
            Err(FetchErr::Retryable(msg)) => {
                last = msg;
                if attempt < RETRIES {
                    thread::sleep(Duration::from_millis(1500 * (attempt as u64 + 1)));
                }
            }
        }
    }
    Err(format!("{} failed after {} attempts: {}", what, RETRIES + 1, last))
}

fn http_get(agent: &ureq::Agent, url: &str, accept: &str, user_agent: &str, token: &str) -> Result<String, String> {
    with_retries("request", || {
        let mut req = agent
            .get(url)
            .set("User-Agent", user_agent)
            .set("Accept", accept);
        if !token.is_empty() {
            req = req.set("Authorization", &format!("Bearer {}", token));
        }
        match req.call() {
            Ok(resp) => match resp.into_string() {
                Ok(text) => Ok(text),
                Err(e) => Err(FetchErr::Retryable(format!("read body failed: {}", e))),
            },
            Err(e) => Err(classify_http(e, url)),
        }
    })
}

fn http_post_json(agent: &ureq::Agent, url: &str, body: &str, token: &str) -> Result<String, String> {
    with_retries("request", || {
        match agent
            .post(url)
            .set("User-Agent", UA_API)
            .set("Accept", "application/json")
            .set("Content-Type", "application/json")
            .set("Authorization", &format!("Bearer {}", token))
            .send_string(body)
        {
            Ok(resp) => match resp.into_string() {
                Ok(text) => Ok(text),
                Err(e) => Err(FetchErr::Retryable(format!("read body failed: {}", e))),
            },
            Err(e) => Err(classify_http(e, url)),
        }
    })
}

fn graphql(agent: &ureq::Agent, token: &str, query: &str, variables: Value) -> Result<Value, String> {
    let payload = json!({"query": query, "variables": variables}).to_string();
    let raw = http_post_json(agent, GRAPHQL_URL, &payload, token)?;
    let data: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid GraphQL JSON: {}", e))?;
    if let Some(errors) = data.get("errors").and_then(|x| x.as_array()) {
        if !errors.is_empty() {
            let message = errors[0]
                .get("message")
                .and_then(|x| x.as_str())
                .unwrap_or("unknown GraphQL error");
            return Err(format!("GraphQL error: {}", message));
        }
    }
    let payload = data.get("data").cloned().unwrap_or(Value::Null);
    if !payload.is_object() {
        return Err(String::from("GraphQL response has no data"));
    }
    Ok(payload)
}

// ---------------------------------------------------------------------------
// GraphQL sources: viewer profile + contributions calendar
// ---------------------------------------------------------------------------

fn dedupe_days(mut days: Vec<(String, i64)>) -> Vec<(String, i64)> {
    // Last occurrence wins per date, keys ascending — same as the Python dict.
    let mut by_date: BTreeMap<String, i64> = BTreeMap::new();
    for (d, c) in days.drain(..) {
        by_date.insert(d, c);
    }
    by_date.into_iter().collect()
}

fn graphql_profile(agent: &ureq::Agent, token: &str) -> Result<(String, Value), String> {
    let viewer = graphql(agent, token, PROFILE_QUERY, empty_object())?
        .get("viewer")
        .cloned()
        .unwrap_or(Value::Null);
    if jstr(&viewer, "login").is_empty() {
        return Err(String::from("unexpected GraphQL profile payload"));
    }
    let collection = jobj(&viewer, "contributionsCollection");
    let calendar = jobj(&collection, "contributionCalendar");
    let mut raw_days: Vec<(String, i64)> = Vec::new();
    for week in jarr(&calendar, "weeks") {
        for day in jarr(&week, "contributionDays") {
            let d = jstr(&day, "date");
            if !d.is_empty() {
                raw_days.push((d, jint(&day, "contributionCount")));
            }
        }
    }
    let days = dedupe_days(raw_days);
    if days.len() < MIN_CALENDAR_DAYS {
        return Err(format!("GraphQL contribution calendar returned only {} days", days.len()));
    }
    let profile = json!({
        "followers": jint(&jobj(&viewer, "followers"), "totalCount"),
        "following": jint(&jobj(&viewer, "following"), "totalCount"),
        "created_at": jstr(&viewer, "createdAt"),
        "contributions_year": jint(&calendar, "totalContributions"),
        "contributions_private_year": jint(&collection, "restrictedContributionsCount"),
        "days": days.iter().map(|(d, c)| json!({"d": d, "c": c})).collect::<Vec<_>>(),
    });
    Ok((jstr(&viewer, "login"), profile))
}

// ---------------------------------------------------------------------------
// GraphQL sources: celestia-island organization repositories
// ---------------------------------------------------------------------------

fn graphql_org_repos(agent: &ureq::Agent, token: &str) -> Result<Value, String> {
    let mut cursor: Option<String> = None;
    let mut total: i64 = 0;
    let mut nodes: Vec<Value> = Vec::new();
    let mut pages = 1usize;
    loop {
        let variables = json!({"cursor": cursor, "org": ORG});
        let repositories = graphql(agent, token, ORG_REPOS_QUERY, variables)?
            .get("organization")
            .cloned()
            .unwrap_or(Value::Null)
            .get("repositories")
            .cloned()
            .unwrap_or(Value::Null);
        if !repositories.is_object() {
            return Err(String::from("unexpected GraphQL organization repositories payload"));
        }
        if pages == 1 {
            total = jint(&repositories, "totalCount");
        }
        nodes.extend(jarr(&repositories, "nodes"));
        let page_info = jobj(&repositories, "pageInfo");
        let has_next = page_info.get("hasNextPage").and_then(|x| x.as_bool()).unwrap_or(false);
        if !has_next || pages >= MAX_REPO_PAGES {
            break;
        }
        cursor = page_info
            .get("endCursor")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        pages += 1;
    }

    // Dedupe by name, first occurrence wins.
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut unique: Vec<Value> = Vec::new();
    for node in nodes {
        let name = jstr(&node, "name");
        if name.is_empty() || !seen.insert(name) {
            continue;
        }
        unique.push(node);
    }
    if total != 0 && unique.len() as i64 != total {
        log(&format!("warning: GraphQL returned {} repo nodes but totalCount is {}", unique.len(), total));
    }

    let stars_of = |node: &Value| jint(node, "stargazerCount");
    let name_of = |node: &Value| jstr(node, "name");
    let lang_of = |node: &Value| jobj(node, "primaryLanguage").get("name").and_then(|x| x.as_str()).unwrap_or_default().to_string();

    let public_nodes: Vec<&Value> = unique.iter().filter(|n| jstr(n, "visibility") == "PUBLIC").collect();
    let private_nodes: Vec<&Value> = unique.iter().filter(|n| jstr(n, "visibility") == "PRIVATE").collect();

    let mut language_counts: BTreeMap<String, i64> = BTreeMap::new();
    for node in &unique {
        let lang = lang_of(node);
        if !lang.is_empty() {
            *language_counts.entry(lang).or_insert(0) += 1;
        }
    }

    let mut ranked_public = public_nodes.clone();
    ranked_public.sort_by(|a, b| {
        stars_of(b).cmp(&stars_of(a)).then_with(|| name_of(a).cmp(&name_of(b)))
    });
    let mut ranked_private = private_nodes.clone();
    ranked_private.sort_by(|a, b| {
        let pushed = |n: &Value| parse_iso_stamp(&jstr(n, "pushedAt")).unwrap_or(0);
        stars_of(b)
            .cmp(&stars_of(a))
            .then_with(|| pushed(b).cmp(&pushed(a)))
            .then_with(|| name_of(a).cmp(&name_of(b)))
    });

    let public_pick: Vec<&Value> = ranked_public.iter().take(PUBLIC_TOP_LIMIT).copied().collect();
    let private_slots = PRIVATE_TOP_MIN.max(TOP_REPOS_LIMIT - public_pick.len());
    let private_pick: Vec<&Value> = ranked_private.iter().take(private_slots).copied().collect();
    let mut top: Vec<&Value> = public_pick;
    top.extend(private_pick);
    top.truncate(TOP_REPOS_LIMIT);
    if top.len() < TOP_REPOS_LIMIT {
        let have = top.len();
        let extra: Vec<&Value> = ranked_public
            .iter()
            .skip(PUBLIC_TOP_LIMIT)
            .take(TOP_REPOS_LIMIT - have)
            .copied()
            .collect();
        top.extend(extra);
    }

    let stars_total: i64 = unique.iter().map(stars_of).sum();
    // Python: langs sorted by (-count, name). Built outside the json! macro
    // because the macro expression fragment cannot hold let statements.
    let mut lang_pairs: Vec<(String, i64)> = language_counts.into_iter().collect();
    lang_pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let langs_value: Vec<Value> = lang_pairs
        .into_iter()
        .map(|(l, n)| json!({"l": l, "n": n}))
        .collect();
    Ok(json!({
        "total": if total != 0 { total } else { unique.len() as i64 },
        "public": public_nodes.len() as i64,
        "private": private_nodes.len() as i64,
        "stars": stars_total,
        "top_repos": top.iter().map(|n| json!({
            "name": jstr(n, "name"),
            "stars": jint(n, "stargazerCount"),
            "lang": lang_of(n),
            "url": jstr(n, "url"),
            "private": n.get("isPrivate").and_then(|x| x.as_bool()).unwrap_or(false),
        })).collect::<Vec<_>>(),
        "langs": langs_value,
    }))
}

// ---------------------------------------------------------------------------
// Public sources: personal profile, org repositories, contributions HTML
// ---------------------------------------------------------------------------

fn fetch_json(agent: &ureq::Agent, url: &str, token: &str) -> Result<Value, String> {
    let raw = http_get(agent, url, "application/vnd.github+json", UA_API, token)?;
    serde_json::from_str(&raw).map_err(|e| format!("invalid JSON from {}: {}", url, e))
}

fn fetch_public_profile(agent: &ureq::Agent, token: &str) -> Result<Value, String> {
    let data = fetch_json(agent, &format!("{}/users/{}", API, USER), token)?;
    if jstr(&data, "login").is_empty() {
        return Err(String::from("unexpected profile payload from the GitHub API"));
    }
    Ok(json!({
        "login": jstr(&data, "login"),
        "followers": jint(&data, "followers"),
        "following": jint(&data, "following"),
        "created_at": jstr(&data, "created_at"),
        "public_repos": jint(&data, "public_repos"),
    }))
}

fn fetch_public_org_repos(agent: &ureq::Agent, token: &str) -> Result<Vec<Value>, String> {
    let mut repos: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for page in 1..=MAX_REPO_PAGES {
        let url = format!("{}/orgs/{}/repos?per_page=100&page={}", API, ORG, page);
        let batch = fetch_json(agent, &url, token)?;
        let items = batch.as_array().cloned().unwrap_or_default();
        if items.is_empty() {
            break;
        }
        for item in &items {
            let full = jstr(item, "full_name");
            let full = if full.is_empty() { jstr(item, "name") } else { full };
            if full.is_empty() || !seen.insert(full) {
                continue;
            }
            repos.push(item.clone());
        }
        if items.len() < 100 {
            break;
        }
    }
    Ok(repos)
}

/// Parse [{'d': 'YYYY-MM-DD', 'c': n}] from the public contributions calendar HTML.
/// Mirrors scripts/github_stats.py parse_contributions_html: each day <td> carries
/// data-date and a contribution-day-component-<n>-<m> id; the matching <tool-tip
/// for="<same id"> text holds "<n> contributions".
fn parse_contributions_html(html: &str) -> Result<Vec<(String, i64)>, String> {
    use std::collections::HashMap;
    // tool-tip for="contribution-day-component-N-M">...text...</tool-tip>
    let mut counts: HashMap<String, i64> = HashMap::new();
    let mut rest = html;
    while let Some(pos) = rest.find("<tool-tip") {
        let after = &rest[pos..];
        let tag_end = match after.find('>') {
            Some(i) => i,
            None => break,
        };
        let tag = &after[..tag_end];
        let body_start = pos + tag_end + 1;
        let body_end = match rest[body_start..].find("</tool-tip>") {
            Some(i) => body_start + i,
            None => break,
        };
        let body = &rest[body_start..body_end];
        if let Some(id) = attr_value(tag, "for") {
            let text: String = strip_tags(body);
            counts.insert(id.to_string(), contribution_count(&text));
        }
        rest = &rest[body_end..];
    }
    // <td ... data-date="YYYY-MM-DD" ...> containing id="contribution-day-component-N-M"
    let mut by_id: HashMap<String, String> = HashMap::new();
    let mut rest = html;
    while let Some(pos) = rest.find("<td") {
        let after = &rest[pos..];
        let tag_end = match after.find('>') {
            Some(i) => i,
            None => break,
        };
        let tag = &after[..tag_end];
        if let Some(date) = attr_value(tag, "data-date") {
            if let Some(id) = attr_value(tag, "id") {
                if id.starts_with("contribution-day-component-") {
                    by_id.insert(id.to_string(), date.to_string());
                }
            }
        }
        rest = &rest[tag_end..];
    }
    if by_id.is_empty() {
        return Err(String::from("could not parse the contribution calendar (no day cells found)"));
    }
    let mut raw: Vec<(String, i64)> = Vec::new();
    for (id, date) in &by_id {
        let c = counts.get(id).copied().unwrap_or(0);
        raw.push((date.clone(), c));
    }
    raw.sort_by(|a, b| a.0.cmp(&b.0));
    let days = dedupe_days(raw);
    if days.len() < MIN_CALENDAR_DAYS {
        return Err(format!(
            "contribution calendar parsed only {} days; refusing to write a truncated snapshot",
            days.len()
        ));
    }
    Ok(days)
}

/// Value of attribute `name` inside a tag string like `<td id="x" data-date="y">`.
fn attr_value<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    // Match name="value" with an optional space before the name and either quote style.
    let mut search = tag;
    while let Some(pos) = search.find(name) {
        let before_ok = pos == 0 || matches!(search.as_bytes()[pos - 1], b' ' | b'\t' | b'\n' | b'\r' | b'<');
        let after = &search[pos + name.len()..];
        let eq = after.strip_prefix('=');
        if before_ok {
            if let Some(tail) = eq {
                let tail = tail.trim_start();
                if let Some(quote) = tail.chars().next().filter(|c| *c == '"' || *c == '\'') {
                    let body = &tail[1..];
                    if let Some(end) = body.find(quote) {
                        return Some(&body[..end]);
                    }
                }
            }
        }
        search = &search[pos + name.len()..];
    }
    None
}

fn strip_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

/// Mirror TIP_COUNT_RE = r"(\d+)\s+contribution" from scripts/github_stats.py:
/// take the first run of digits that is immediately followed (after spaces) by
/// the word "contribution". A tooltip like "No contributions on March 21st."
/// therefore yields 0, not 21.
fn contribution_count(text: &str) -> i64 {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let digits = &text[start..i];
        let mut j = i;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if text[j..].starts_with("contribution") {
            return digits.parse().unwrap_or(0);
        }
    }
    0
}

fn build_public_snapshot(agent: &ureq::Agent, token: &str) -> Result<Value, String> {
    let profile = fetch_public_profile(agent, token)?;
    let repos_raw = fetch_public_org_repos(agent, token)?;
    let html = http_get(agent, CONTRIBUTIONS_URL, "text/html", UA_HTML, token)?;
    let days = parse_contributions_html(&html)?;
    let metrics = compute_metrics(&days);

    let mut language_counts: BTreeMap<String, i64> = BTreeMap::new();
    for repo in &repos_raw {
        let lang = jstr(repo, "language");
        if !lang.is_empty() {
            *language_counts.entry(lang).or_insert(0) += 1;
        }
    }
    let mut ranked = repos_raw.clone();
    ranked.sort_by(|a, b| {
        let stars = |v: &Value| jint(v, "stargazers_count");
        let name = |v: &Value| {
            let f = jstr(v, "full_name");
            if f.is_empty() { jstr(v, "name") } else { f }
        };
        stars(b).cmp(&stars(a)).then_with(|| name(a).cmp(&name(b)))
    });
    let mut lang_pairs: Vec<(String, i64)> = language_counts.into_iter().collect();
    lang_pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let stars_total: i64 = repos_raw.iter().map(|r| jint(r, "stargazers_count")).sum();
    let top: Vec<Value> = ranked
        .iter()
        .take(TOP_REPOS_LIMIT)
        .map(|repo| {
            let lang = jstr(repo, "language");
            json!({
                "name": jstr(repo, "name"),
                "stars": jint(repo, "stargazers_count"),
                "lang": if lang.is_empty() { "" } else { lang.as_str() },
                "url": jstr(repo, "html_url"),
                "private": false,
            })
        })
        .collect();
    Ok(json!({
        "schema": SCHEMA_VERSION,
        "login": profile.get("login").cloned().unwrap_or(json!(USER)),
        "fetched_at": now_stamp_url(),
        "scope": "public",
        "org": ORG,
        "profile": {
            "followers": profile.get("followers").cloned().unwrap_or(json!(0)),
            "following": profile.get("following").cloned().unwrap_or(json!(0)),
            "created_at": profile.get("created_at").cloned().unwrap_or(Value::Null),
        },
        "repos": {
            "total": repos_raw.len() as i64,
            "public": repos_raw.len() as i64,
            "private": 0i64,
        },
        "totals": {
            "stars": stars_total,
            "contributions_year": metrics.get("total").cloned().unwrap_or(json!(0)),
            "contributions_private_year": 0i64,
        },
        "days": days.iter().map(|(d, c)| json!({"d": d, "c": c})).collect::<Vec<_>>(),
        "recent28": metrics.get("recent28").cloned().unwrap_or(Value::Null),
        "weeks": metrics.get("weeks").cloned().unwrap_or(Value::Null),
        "streak": metrics.get("streak").cloned().unwrap_or(Value::Null),
        "best_day": metrics.get("best_day").cloned().unwrap_or(Value::Null),
        "types": fetch_activity_types(agent, token),
        "top_repos": top,
        "langs": lang_pairs.into_iter().map(|(l, n)| json!({"l": l, "n": n})).collect::<Vec<_>>(),
    }))
}

// ---------------------------------------------------------------------------
// Metrics (streak / best day / recent28 / weeks) over the calendar days
// ---------------------------------------------------------------------------

fn compute_metrics(days: &[(String, i64)]) -> Value {
    let total: i64 = days.iter().map(|(_, c)| c).sum();

    let mut week_sums: BTreeMap<i64, i64> = BTreeMap::new();
    for (d, c) in days {
        if let Some(epoch_day) = parse_iso_date(d) {
            *week_sums.entry(week_start(epoch_day)).or_insert(0) += c;
        }
    }
    let weeks: Vec<Value> = week_sums
        .iter()
        .rev()
        .take(12)
        .map(|(sunday, c)| json!({"w": iso_date(*sunday), "c": c}))
        .collect();
    // ascending order for the snapshot (BTreeMap reverse iteration gave newest first)
    let mut weeks = weeks;
    weeks.reverse();

    let current = days.iter().rev().take_while(|(_, c)| *c > 0).count() as i64;
    let mut longest: i64 = 0;
    let mut run: i64 = 0;
    for (_, c) in days {
        run = if *c > 0 { run + 1 } else { 0 };
        if run > longest {
            longest = run;
        }
    }

    // max by count, earliest date wins ties: days are ascending, strict > keeps the first maximum.
    let mut best: Option<&(String, i64)> = None;
    for d in days {
        match best {
            Some((_, bc)) if *bc >= d.1 => {}
            _ => best = Some(d),
        }
    }
    let best = best.cloned().unwrap_or((String::new(), 0));

    json!({
        "total": total,
        "recent28": days.iter().rev().take(28).rev().map(|(d, c)| json!({"d": d, "c": c})).collect::<Vec<_>>(),
        "weeks": weeks,
        "streak": {"current": current, "longest": longest},
        "best_day": {"d": best.0, "c": best.1},
    })
}

// ---------------------------------------------------------------------------
// Best-effort PUSH/PR/ISSUE/REVIEW counts from public events
// ---------------------------------------------------------------------------

fn fetch_activity_types(agent: &ureq::Agent, token: &str) -> Value {
    let mut counts: BTreeMap<&str, i64> = BTreeMap::new();
    counts.insert("PUSH", 0);
    counts.insert("PR", 0);
    counts.insert("ISSUE", 0);
    counts.insert("REVIEW", 0);
    let cutoff = now_epoch_secs() - EVENT_WINDOW_DAYS * 86400;
    let mut fatal: Option<String> = None;
    for page in 1..=MAX_EVENT_PAGES {
        let url = format!("{}/users/{}/events/public?per_page=100&page={}", API, USER, page);
        let payload = match http_get(agent, &url, "application/vnd.github+json", UA_API, token) {
            Ok(bytes) => bytes,
            Err(e) => {
                fatal = Some(e);
                break;
            }
        };
        let events: Value = match serde_json::from_str(&payload) {
            Ok(v) => v,
            Err(e) => {
                fatal = Some(format!("unexpected events payload: {}", e));
                break;
            }
        };
        let list = events.as_array().cloned().unwrap_or_default();
        if list.is_empty() {
            break;
        }
        for event in &list {
            let when = parse_iso_stamp(&jstr(event, "created_at")).unwrap_or(i64::MIN);
            if when < cutoff {
                continue;
            }
            let bucket = match jstr(event, "type").as_str() {
                "PushEvent" => Some("PUSH"),
                "PullRequestEvent" => Some("PR"),
                "IssuesEvent" => Some("ISSUE"),
                "PullRequestReviewEvent" => Some("REVIEW"),
                _ => None,
            };
            if let Some(bucket) = bucket {
                *counts.entry(bucket).or_insert(0) += 1;
            }
        }
        if list.len() < 100 {
            break;
        }
    }
    if let Some(e) = fatal {
        log(&format!("warning: public events unavailable ({}); types set to 0", e));
    }
    json!({
        "PUSH": counts["PUSH"],
        "PR": counts["PR"],
        "ISSUE": counts["ISSUE"],
        "REVIEW": counts["REVIEW"],
    })
}

// ---------------------------------------------------------------------------
// Snapshot assembly and atomic write
// ---------------------------------------------------------------------------

/// The scope currently stored on disk ("all" / "public"), if readable.
fn read_existing_scope(data_file: &str) -> Option<String> {
    let raw = std::fs::read_to_string(data_file).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    value.get("scope").and_then(|s| s.as_str()).map(|s| s.to_string())
}

fn env_flag(name: &str) -> bool {
    match std::env::var(name) {
        Ok(v) => {
            let v = v.trim();
            !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")
        }
        Err(_) => false,
    }
}

/// Full snapshot (scope "all"): GraphQL viewer + celestia-island org repos.
/// Needs a token; mirrors scripts/github_stats.py build_all_snapshot.
fn build_all_snapshot(agent: &ureq::Agent, token: &str) -> Result<Value, String> {
    let (login, profile) = graphql_profile(agent, token)?;
    let repos = graphql_org_repos(agent, token)?;
    let days_value = profile.get("days").cloned().unwrap_or(Value::Null);
    let days: Vec<(String, i64)> = days_value
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|d| (jstr(&d, "d"), jint(&d, "c")))
        .collect();
    let metrics = compute_metrics(&days);
    let calendar_sum: i64 = days.iter().map(|(_, c)| c).sum();
    let contributions_year = jint(&profile, "contributions_year");
    if calendar_sum != contributions_year {
        log(&format!("warning: calendar day sum {} differs from totalContributions {}", calendar_sum, contributions_year));
    }
    Ok(json!({
        "schema": SCHEMA_VERSION,
        "login": login,
        "fetched_at": now_stamp_url(),
        "scope": "all",
        "org": ORG,
        "profile": {
            "followers": profile.get("followers").cloned().unwrap_or(json!(0)),
            "following": profile.get("following").cloned().unwrap_or(json!(0)),
            "created_at": profile.get("created_at").cloned().unwrap_or(Value::Null),
        },
        "repos": {
            "total": repos.get("total").cloned().unwrap_or(json!(0)),
            "public": repos.get("public").cloned().unwrap_or(json!(0)),
            "private": repos.get("private").cloned().unwrap_or(json!(0)),
        },
        "totals": {
            "stars": repos.get("stars").cloned().unwrap_or(json!(0)),
            "contributions_year": contributions_year,
            "contributions_private_year": profile.get("contributions_private_year").cloned().unwrap_or(json!(0)),
        },
        "days": days_value,
        "recent28": metrics.get("recent28").cloned().unwrap_or(Value::Null),
        "weeks": metrics.get("weeks").cloned().unwrap_or(Value::Null),
        "streak": metrics.get("streak").cloned().unwrap_or(Value::Null),
        "best_day": metrics.get("best_day").cloned().unwrap_or(Value::Null),
        "types": fetch_activity_types(agent, token),
        "top_repos": repos.get("top_repos").cloned().unwrap_or(Value::Null),
        "langs": repos.get("langs").cloned().unwrap_or(Value::Null),
    }))
}

fn refresh_once(agent: &ureq::Agent, token: &str, data_file: &str) -> Result<String, String> {
    let started = std::time::Instant::now();
    let existing_scope = read_existing_scope(data_file);
    let existing_is_all = existing_scope.as_deref() == Some("all");
    let allow_public_only = env_flag("ALLOW_PUBLIC_ONLY");

    let snapshot = if !token.is_empty() {
        match build_all_snapshot(agent, token) {
            Ok(snapshot) => snapshot,
            Err(e) => {
                if existing_is_all && !allow_public_only {
                    return Ok(format!(
                        "kept the existing all-scope snapshot: all-scope fetch failed ({}) and a public downgrade would drop private figures; set ALLOW_PUBLIC_ONLY=1 to override",
                        e
                    ));
                }
                log(&format!("warning: all-scope fetch failed ({}); falling back to the public scope", e));
                build_public_snapshot(agent, token)?
            }
        }
    } else if existing_is_all && !allow_public_only {
        return Ok(String::from(
            "kept the existing all-scope snapshot: no GITHUB_TOKEN/GH_TOKEN, and a public downgrade would drop private figures; set ALLOW_PUBLIC_ONLY=1 to override",
        ));
    } else {
        build_public_snapshot(agent, "")?
    };

    let mut bytes = serde_json::to_string_pretty(&snapshot)
        .map_err(|e| format!("serialize snapshot: {}", e))?;
    bytes.push('\n');

    if let Some(parent) = std::path::Path::new(data_file).parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {}", parent.display(), e))?;
    }
    let tmp = format!("{}.tmp", data_file);
    std::fs::write(&tmp, bytes.as_bytes())
        .map_err(|e| format!("cannot write {}: {} (is the served root writable?)", tmp, e))?;
    std::fs::rename(&tmp, data_file)
        .map_err(|e| format!("cannot publish {}: {}", data_file, e))?;
    let repos_obj = jobj(&snapshot, "repos");
    let totals = jobj(&snapshot, "totals");
    let days_len = snapshot.get("days").and_then(|d| d.as_array()).map(|a| a.len()).unwrap_or(0);
    Ok(format!("snapshot refreshed in {:?}: {} days, contrib {}, repos {}/{}/{}, scope {} -> {} ({} KiB)",
        started.elapsed(),
        days_len,
        jint(&totals, "contributions_year"),
        jint(&repos_obj, "total"),
        jint(&repos_obj, "public"),
        jint(&repos_obj, "private"),
        jstr(&snapshot, "scope"),
        data_file,
        bytes.len() / 1024,
    ))
}

// fetched_at must match the Python format exactly: 2026-12-18T03:22:28Z.
fn now_stamp_url() -> String {
    let secs = now_epoch_secs();
    let (y, m, d) = civil_from_days(secs.div_euclid(86400));
    let rem = secs.rem_euclid(86400);
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, rem / 3600, (rem % 3600) / 60, rem % 60)
}


// ---------------------------------------------------------------------------
// Supervision: static-web-server child + hourly refresh loop
// ---------------------------------------------------------------------------

fn server_candidates() -> Vec<String> {
    let mut list = Vec::new();
    if let Ok(custom) = std::env::var("SERVER_BIN") {
        if !custom.trim().is_empty() {
            list.push(custom.trim().to_string());
        }
    }
    list.push(String::from("/usr/local/bin/static-web-server"));
    list.push(String::from("/static-web-server"));
    list.push(String::from("/usr/bin/static-web-server"));
    list
}

fn spawn_server() -> Child {
    let mut last_err = String::new();
    for bin in server_candidates() {
        match Command::new(&bin).spawn() {
            Ok(child) => {
                log(&format!("static-web-server spawned at {}", bin));
                return child;
            }
            Err(e) => last_err = format!("{}: {}", bin, e),
        }
    }
    log(&format!("fatal: cannot spawn static-web-server ({})", last_err));
    std::process::exit(1);
}

fn server_dead(child: &mut Child) -> bool {
    matches!(child.try_wait(), Ok(Some(_)))
}

fn main() {
    let token = std::env::var("GITHUB_TOKEN")
        .or_else(|_| std::env::var("GH_TOKEN"))
        .map(|t| t.trim().to_string())
        .unwrap_or_default();
    let interval: u64 = std::env::var("REFRESH_SECS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(3600)
        .max(300);
    let data_file = std::env::var("DATA_FILE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| String::from("/public/data/github.json"));

    log(&format!(
        "hk-refresher up: refresh={}s data={} token={}",
        interval,
        data_file,
        if token.is_empty() {
            "none (public scope; set GITHUB_TOKEN or GH_TOKEN for the all scope)"
        } else {
            "present (all scope)"
        },
    ));

    let agent = agent();
    let mut child = spawn_server();

    loop {
        if server_dead(&mut child) {
            log("fatal: static-web-server exited; shutting down so the restart policy takes over");
            std::process::exit(1);
        }
        match refresh_once(&agent, &token, &data_file) {
            Ok(summary) => log(&summary),
            Err(e) => log(&format!("refresh failed, keeping previous snapshot: {}", e)),
        }
        // Sleep one second at a time so a dead server is noticed within a second.
        for _ in 0..interval {
            if server_dead(&mut child) {
                break;
            }
            thread::sleep(Duration::from_secs(1));
        }
    }
}


// ---------------------------------------------------------------------------
// Tests: date math and streak/best semantics locked to the Python definitions
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_parse_matches_python_rules() {
        assert_eq!(attr_value("<td class=\"x\" data-date=\"2026-12-18\" id=\"contribution-day-component-1-2\">", "data-date"), Some("2026-12-18"));
        assert_eq!(attr_value("<tool-tip for=\"contribution-day-component-1-2\" class=\"x\">", "for"), Some("contribution-day-component-1-2"));
        assert_eq!(attr_value("<td data-date=\"2026-12-18\">", "missing"), None);
        assert_eq!(strip_tags("<span>5</span> contributions"), "5 contributions");
        assert_eq!(contribution_count("12 contributions"), 12);
        assert_eq!(contribution_count("No contributions on March 21st."), 0);
        assert_eq!(contribution_count(&strip_tags("<b>3</b> contribution on that day")), 3);
        // A tiny calendar below MIN_CALENDAR_DAYS must be rejected, not silently written.
        let mut html = String::new();
        for i in 0..40 {
            let day = iso_date(parse_iso_date("2026-11-01").unwrap() + i);
            let id = format!("contribution-day-component-0-{}", i);
            html.push_str(&format!("<td data-date=\"{}\" id=\"{}\"></td>\n", day, id));
            html.push_str(&format!("<tool-tip for=\"{}\">{} contributions</tool-tip>\n", id, i % 3));
        }
        assert!(parse_contributions_html(&html).is_err());
    }

    #[test]
    fn civil_roundtrip() {

        for days in [0i64, 1, 19700, 20000, 20635] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(iso_date(0), "1970-01-01");
        assert_eq!(parse_iso_date("2026-12-18"), Some(days_from_civil(2026, 12, 18)));
    }

    #[test]
    fn weeks_start_on_sunday() {
        // 2026-12-13 was a Sunday, so the week containing 2026-12-15 starts there.
        let mid = parse_iso_date("2026-12-15").unwrap();
        assert_eq!(iso_date(week_start(mid)), "2026-12-13");
        let sunday = parse_iso_date("2026-12-13").unwrap();
        assert_eq!(iso_date(week_start(sunday)), "2026-12-13");
    }

    #[test]
    fn metrics_match_python_definitions() {
        let days: Vec<(String, i64)> = [
            ("2026-01-01", 0),
            ("2026-01-02", 5),
            ("2026-01-03", 5),
            ("2026-01-04", 0),
            ("2026-01-05", 3),
            ("2026-01-06", 8),
        ]
        .iter()
        .map(|(d, c)| (d.to_string(), *c))
        .collect();
        let m = compute_metrics(&days);
        let streak = jobj(&m, "streak");
        assert_eq!(jint(&streak, "current"), 2);
        assert_eq!(jint(&streak, "longest"), 2);
        let best = jobj(&m, "best_day");
        assert_eq!(jstr(&best, "d"), "2026-01-06");
        assert_eq!(jint(&best, "c"), 8);
        assert_eq!(jint(&m, "total"), 21);
    }

    #[test]
    fn best_day_tie_resolves_earliest() {
        let days: Vec<(String, i64)> = [("2026-02-01", 7), ("2026-02-02", 7)]
            .iter()
            .map(|(d, c)| (d.to_string(), *c))
            .collect();
        let m = compute_metrics(&days);
        assert_eq!(jstr(&jobj(&m, "best_day"), "d"), "2026-02-01");
    }

    #[test]
    fn stamp_formats_match_python() {
        let (y, m, d) = civil_from_days(20635);
        assert_eq!((y, m, d), (2026, 7, 1));
        assert_eq!(now_stamp_url().len(), 20);
    }
}