//! RSS feeds and the rules that download from them.
//!
//! Feeds are fetched on a timer. A rule picks items by title and says
//! where the torrent goes; it applies to items that show up after the
//! feed was first read, so adding a feed or a rule never starts a pile of
//! old downloads. Anything listed can still be added by hand.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ferrite_engine::{AddOptions, InfoHash, hex};
use serde_json::{Value, json};

use crate::Controller;
use crate::cross_seed::{Fetcher, attribute, element, unescape};

pub(crate) const FILE: &str = "rss.json";
/// Items kept for display, per feed.
const MAX_ITEMS: usize = 200;
/// Item ids remembered per feed, so nothing is downloaded twice.
const MAX_SEEN: usize = 5000;
const MAX_FEEDS: usize = 200;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Item {
    /// The feed's own id for the item, or its link.
    pub id: String,
    pub title: String,
    /// A magnet link, or the address of a `.torrent`.
    pub link: String,
    pub published: String,
    /// The torrent it became, once added.
    pub added: Option<String>,
    /// Why adding it failed.
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Feed {
    pub url: String,
    pub name: String,
    pub items: Vec<Item>,
    seen: BTreeSet<String>,
    /// When it was last read successfully (seconds since 1970).
    pub fetched: Option<u64>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rule {
    pub name: String,
    pub enabled: bool,
    pub must_contain: String,
    pub must_not_contain: String,
    /// Feed addresses the rule looks at; empty means every feed.
    pub feeds: Vec<String>,
    pub category: String,
    pub save_path: String,
    pub tags: Vec<String>,
    pub paused: bool,
}

#[derive(Default)]
pub(crate) struct Rss {
    feeds: Vec<Feed>,
    rules: Vec<Rule>,
    last_refresh: Option<Instant>,
}

fn text(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn texts(v: &Value, key: &str) -> Vec<String> {
    v.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default()
}

impl Item {
    fn json(&self) -> Value {
        json!({ "id": self.id, "title": self.title, "link": self.link, "published": self.published, "added": self.added, "error": self.error })
    }

    fn from_json(v: &Value) -> Item {
        let optional = |key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
        Item { id: text(v, "id"), title: text(v, "title"), link: text(v, "link"), published: text(v, "published"), added: optional("added"), error: optional("error") }
    }
}

impl Rule {
    fn json(&self) -> Value {
        json!({
            "name": self.name, "enabled": self.enabled, "must_contain": self.must_contain, "must_not_contain": self.must_not_contain,
            "feeds": self.feeds, "category": self.category, "save_path": self.save_path, "tags": self.tags, "paused": self.paused,
        })
    }

    fn from_json(v: &Value) -> Rule {
        Rule {
            name: text(v, "name"),
            enabled: v.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            must_contain: text(v, "must_contain"),
            must_not_contain: text(v, "must_not_contain"),
            feeds: texts(v, "feeds"),
            category: text(v, "category"),
            save_path: text(v, "save_path"),
            tags: texts(v, "tags"),
            paused: v.get("paused").and_then(Value::as_bool).unwrap_or(false),
        }
    }

    /// Whether the rule wants an item with this title from this feed.
    pub fn matches(&self, feed_url: &str, title: &str) -> bool {
        self.enabled
            && (self.feeds.is_empty() || self.feeds.iter().any(|f| f == feed_url))
            && (self.must_contain.trim().is_empty() || any_alternative(&self.must_contain, title))
            && !any_alternative(&self.must_not_contain, title)
    }
}

/// `a b | c`: the title has both `a` and `b`, or it has `c`. Words may use
/// `*` and `?`; case does not matter.
fn any_alternative(pattern: &str, title: &str) -> bool {
    let title: Vec<char> = title.to_lowercase().chars().collect();
    pattern.split('|').any(|alternative| {
        let mut words = alternative.split_whitespace().peekable();
        words.peek().is_some() && words.all(|word| contains_glob(&title, &word.to_lowercase().chars().collect::<Vec<_>>()))
    })
}

/// Whether some part of `text` matches the wildcard `word`.
fn contains_glob(text: &[char], word: &[char]) -> bool {
    (0..=text.len()).any(|start| glob_prefix(&text[start..], word))
}

/// Whether a prefix of `text` matches `pattern` (`*` any run, `?` one character).
fn glob_prefix(text: &[char], pattern: &[char]) -> bool {
    match pattern.split_first() {
        None => true,
        Some(('*', rest)) => (0..=text.len()).any(|skip| glob_prefix(&text[skip..], rest)),
        Some((p, rest)) => text.split_first().is_some_and(|(c, more)| (*p == '?' || p == c) && glob_prefix(more, rest)),
    }
}

/// Read an RSS 2.0 or Atom document: the feed's title and its items.
pub fn parse_feed(xml: &str) -> (Option<String>, Vec<Item>) {
    let atom = !xml.contains("<item") && xml.contains("<entry");
    let (open, close) = if atom { ("<entry", "</entry>") } else { ("<item", "</item>") };
    let head = &xml[..xml.find(open).unwrap_or(xml.len())];
    let name = element(head, "title").map(unescape).filter(|t| !t.is_empty());

    let mut items = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(open) {
        let Some(len) = rest[start..].find(close) else { break };
        let item = &rest[start..start + len];
        rest = &rest[start + len + close.len()..];
        let Some(title) = element(item, "title").map(unescape) else { continue };
        // The torrent itself is the enclosure where there is one; a plain
        // link often points at a web page about it.
        let link = attribute(item, "<enclosure", "url")
            .or_else(|| attribute(item, "rel=\"enclosure\"", "href"))
            .or_else(|| element(item, "torrent:magnetURI").map(unescape))
            .or_else(|| element(item, "link").map(unescape).filter(|l| !l.is_empty()))
            .or_else(|| attribute(item, "<link", "href"));
        let Some(link) = link else { continue };
        let id = element(item, "guid").or_else(|| element(item, "id")).map(unescape).filter(|i| !i.is_empty()).unwrap_or_else(|| link.clone());
        let published = ["pubDate", "published", "updated"].iter().find_map(|tag| element(item, tag)).map(unescape).unwrap_or_default();
        items.push(Item { id, title, link, published, added: None, error: None });
    }
    (name, items)
}

impl Rss {
    pub fn load(path: &Path) -> Rss {
        let Some(v) = std::fs::read(path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { return Rss::default() };
        let list = |key: &str| v.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
        let feeds = list("feeds")
            .iter()
            .map(|f| Feed {
                url: text(f, "url"),
                name: text(f, "name"),
                items: f.get("items").and_then(Value::as_array).map(|a| a.iter().map(Item::from_json).collect()).unwrap_or_default(),
                seen: texts(f, "seen").into_iter().collect(),
                fetched: f.get("fetched").and_then(Value::as_u64),
                error: None,
            })
            .filter(|f| !f.url.is_empty())
            .collect();
        let rules = list("rules").iter().map(Rule::from_json).filter(|r| !r.name.is_empty()).collect();
        Rss { feeds, rules, last_refresh: None }
    }

    fn save(&self, path: &Path) {
        let feeds: Vec<Value> = self
            .feeds
            .iter()
            .map(|f| json!({ "url": f.url, "name": f.name, "fetched": f.fetched, "seen": f.seen, "items": f.items.iter().map(Item::json).collect::<Vec<_>>() }))
            .collect();
        let body = json!({ "feeds": feeds, "rules": self.rules.iter().map(Rule::json).collect::<Vec<_>>() });
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, serde_json::to_vec_pretty(&body).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    #[cfg(test)]
    pub(crate) fn json_for_tests(&self) -> Value {
        self.json()
    }

    fn json(&self) -> Value {
        let feeds: Vec<Value> = self
            .feeds
            .iter()
            .map(|f| json!({ "url": f.url, "name": f.name, "fetched": f.fetched, "error": f.error, "items": f.items.iter().map(Item::json).collect::<Vec<_>>() }))
            .collect();
        json!({ "feeds": feeds, "rules": self.rules.iter().map(Rule::json).collect::<Vec<_>>() })
    }
}

/// What a rule, or a click, wants done with an item.
struct Wanted {
    feed: String,
    item: Item,
    rule: Option<Rule>,
}

impl Controller {
    fn save_rss(&self, rss: &Rss) {
        if let Some(dir) = self.session.state_dir() {
            rss.save(&dir.join(FILE));
        }
    }

    pub fn rss_json(&self) -> Value {
        self.rss.lock().unwrap().json()
    }

    pub fn rss_add_feed(&self, url: &str, name: Option<&str>) -> Result<(), String> {
        let url = url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("a feed address starts with http:// or https://".into());
        }
        let mut rss = self.rss.lock().unwrap();
        if rss.feeds.iter().any(|f| f.url == url) {
            return Err("that feed is already in the list".into());
        }
        if rss.feeds.len() >= MAX_FEEDS {
            return Err("too many feeds".into());
        }
        let name = name.map(str::trim).filter(|n| !n.is_empty()).unwrap_or(url).to_string();
        rss.feeds.push(Feed { url: url.to_string(), name, ..Feed::default() });
        self.save_rss(&rss);
        Ok(())
    }

    pub fn rss_remove_feed(&self, url: &str) -> Result<(), String> {
        let mut rss = self.rss.lock().unwrap();
        let before = rss.feeds.len();
        rss.feeds.retain(|f| f.url != url);
        if rss.feeds.len() == before {
            return Err("no such feed".into());
        }
        for rule in &mut rss.rules {
            rule.feeds.retain(|f| f != url);
        }
        self.save_rss(&rss);
        Ok(())
    }

    /// Create a rule, or change the given fields of the one with that name.
    pub fn rss_set_rule(&self, params: &Value) -> Result<Value, String> {
        let name = params.get("name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()).ok_or("missing parameter 'name'")?;
        let mut rss = self.rss.lock().unwrap();
        let mut rule = rss.rules.iter().find(|r| r.name == name).cloned().unwrap_or(Rule { name: name.to_string(), enabled: true, ..Rule::default() });
        let string = |key: &str, into: &mut String| {
            if let Some(v) = params.get(key).and_then(Value::as_str) {
                *into = v.trim().to_string();
            }
        };
        string("must_contain", &mut rule.must_contain);
        string("must_not_contain", &mut rule.must_not_contain);
        string("category", &mut rule.category);
        string("save_path", &mut rule.save_path);
        // The command line passes everything as text.
        let flag = |key: &str| match params.get(key) {
            Some(Value::Bool(b)) => Some(*b),
            Some(Value::String(s)) => Some(matches!(s.as_str(), "true" | "1" | "yes" | "on")),
            _ => None,
        };
        if let Some(enabled) = flag("enabled") {
            rule.enabled = enabled;
        }
        if let Some(paused) = flag("paused") {
            rule.paused = paused;
        }
        if params.get("tags").is_some() {
            rule.tags = crate::text_list(params, "tags");
        }
        if params.get("feeds").is_some() {
            rule.feeds = crate::text_list(params, "feeds");
            if let Some(unknown) = rule.feeds.iter().find(|f| !rss.feeds.iter().any(|feed| &feed.url == *f)) {
                return Err(format!("no feed with the address {unknown}"));
            }
        }
        let shown = rule.json();
        match rss.rules.iter_mut().find(|r| r.name == name) {
            Some(existing) => *existing = rule,
            None => rss.rules.push(rule),
        }
        self.save_rss(&rss);
        Ok(shown)
    }

    pub fn rss_remove_rule(&self, name: &str) -> Result<(), String> {
        let mut rss = self.rss.lock().unwrap();
        let before = rss.rules.len();
        rss.rules.retain(|r| r.name != name);
        if rss.rules.len() == before {
            return Err("no such rule".into());
        }
        self.save_rss(&rss);
        Ok(())
    }

    /// Read every feed (or the one at `only`) and download what the rules
    /// ask for. Blocks while it does; not for async code.
    pub fn rss_refresh(&self, only: Option<&str>) -> Result<Value, String> {
        let urls: Vec<String> = self.rss.lock().unwrap().feeds.iter().map(|f| f.url.clone()).filter(|u| only.is_none_or(|o| o == u)).collect();
        if let (Some(only), true) = (only, urls.is_empty()) {
            return Err(format!("no feed with the address {only}"));
        }
        let fetcher = Fetcher::new()?;
        let auto = self.config().rss.auto_download;
        let mut wanted = Vec::new();
        for url in &urls {
            let fetched = fetcher.get(url).map(|body| parse_feed(&String::from_utf8_lossy(&body)));
            let mut rss = self.rss.lock().unwrap();
            let rules = rss.rules.clone();
            let Some(feed) = rss.feeds.iter_mut().find(|f| &f.url == url) else { continue };
            match fetched {
                Err(e) => feed.error = Some(e),
                Ok((_, items)) if items.is_empty() => feed.error = Some("no items found: is this an RSS or Atom feed?".into()),
                Ok((name, items)) => {
                    feed.error = None;
                    // A feed added without a name takes the one it gives itself.
                    if let (true, Some(name)) = (feed.name == feed.url, name) {
                        feed.name = name;
                    }
                    let first_read = feed.fetched.is_none();
                    feed.fetched = Some(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()));
                    let mut list = Vec::with_capacity(items.len());
                    for mut item in items.into_iter().take(MAX_ITEMS) {
                        // Keep what is known about items that were here before.
                        if let Some(old) = feed.items.iter().find(|i| i.id == item.id) {
                            (item.added, item.error) = (old.added.clone(), old.error.clone());
                        }
                        if feed.seen.insert(item.id.clone()) && !first_read && auto {
                            if let Some(rule) = rules.iter().find(|r| r.matches(url, &item.title)) {
                                wanted.push(Wanted { feed: url.clone(), item: item.clone(), rule: Some(rule.clone()) });
                            }
                        }
                        list.push(item);
                    }
                    feed.items = list;
                    while feed.seen.len() > MAX_SEEN {
                        // Ids no longer in the feed go first.
                        let Some(old) = feed.seen.iter().find(|id| !feed.items.iter().any(|i| &i.id == *id)).cloned() else { break };
                        feed.seen.remove(&old);
                    }
                }
            }
        }
        let mut added = 0;
        for want in wanted {
            added += usize::from(self.rss_fetch_and_add(&fetcher, &want).is_ok());
        }
        let mut rss = self.rss.lock().unwrap();
        if only.is_none() {
            rss.last_refresh = Some(Instant::now());
        }
        self.save_rss(&rss);
        Ok(json!({ "feeds": urls.len(), "added": added }))
    }

    /// Add one listed item by hand. Blocks while it downloads the `.torrent`.
    pub fn rss_download(&self, feed: &str, id: &str) -> Result<Value, String> {
        let item = {
            let rss = self.rss.lock().unwrap();
            let feed = rss.feeds.iter().find(|f| f.url == feed).ok_or("no such feed")?;
            feed.items.iter().find(|i| i.id == id).cloned().ok_or("that item is no longer in the feed")?
        };
        let outcome = self.rss_fetch_and_add(&Fetcher::new()?, &Wanted { feed: feed.to_string(), item, rule: None });
        let rss = self.rss.lock().unwrap();
        self.save_rss(&rss);
        Ok(json!({ "hash": hex(&outcome?) }))
    }

    /// Add the torrent behind an item and note the outcome on the item.
    fn rss_fetch_and_add(&self, fetcher: &Fetcher, want: &Wanted) -> Result<InfoHash, String> {
        let outcome = self.rss_add(fetcher, &want.item.link, want.rule.as_ref());
        let mut rss = self.rss.lock().unwrap();
        if let Some(item) = rss.feeds.iter_mut().find(|f| f.url == want.feed).and_then(|f| f.items.iter_mut().find(|i| i.id == want.item.id)) {
            match &outcome {
                Ok(hash) => (item.added, item.error) = (Some(hex(hash)), None),
                Err(e) => item.error = Some(e.clone()),
            }
        }
        outcome
    }

    fn rss_add(&self, fetcher: &Fetcher, link: &str, rule: Option<&Rule>) -> Result<InfoHash, String> {
        let s = &self.session;
        let category = rule.map(|r| r.category.as_str()).filter(|c| !c.is_empty());
        let save = rule
            .map(|r| r.save_path.as_str())
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| category.and_then(|c| self.category_save_path(c)));
        let (save, move_to) = self.destination(save);
        let paused = rule.is_some_and(|r| r.paused);
        let added = if link.starts_with("magnet:") {
            s.add_magnet(link, save)
        } else {
            let bytes = fetcher.get(link)?;
            s.add_torrent_with(&bytes, AddOptions { save_dir: save, paused: paused.then_some(true), ..AddOptions::default() })
        };
        let hash = match added {
            Ok(hash) => hash,
            // Already in the list: nothing to do, and no reason to complain.
            Err(ferrite_engine::Error::Duplicate) => return Err("already in the list".into()),
            Err(e) => return Err(e.to_string()),
        };
        self.move_when_complete(&hash, move_to);
        if let Some(rule) = rule {
            self.add_tags(&hash, &rule.tags);
        }
        if let Some(category) = category {
            let _ = self.set_category(&hash, category);
        }
        if paused && link.starts_with("magnet:") {
            let _ = s.pause(&hash);
        }
        Ok(hash)
    }

    /// Whether it is time for the background thread to read the feeds.
    pub(crate) fn rss_due(&self) -> bool {
        let cfg = self.config().rss;
        let rss = self.rss.lock().unwrap();
        cfg.enabled && !rss.feeds.is_empty() && rss.last_refresh.is_none_or(|at| at.elapsed() >= Duration::from_secs(cfg.refresh_minutes as u64 * 60))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_rss_and_atom() {
        let rss = r#"<?xml version="1.0"?><rss><channel><title>My &amp; feed</title><link>http://site/</link>
            <item><title><![CDATA[Show S01E02 1080p]]></title><link>http://site/page/2</link>
              <guid isPermaLink="false">id-2</guid><pubDate>Thu, 17 Dec 2026 20:00:00 GMT</pubDate>
              <enclosure url="http://site/dl/2.torrent?a=1&amp;b=2" length="100" type="application/x-bittorrent"/></item>
            <item><title>Show S01E01 720p</title><link>magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567</link></item>
            <item><title>No link</title></item>
            </channel></rss>"#;
        let (name, items) = parse_feed(rss);
        assert_eq!(name.as_deref(), Some("My & feed"));
        assert_eq!(items.len(), 2);
        assert_eq!((items[0].id.as_str(), items[0].title.as_str(), items[0].link.as_str()), ("id-2", "Show S01E02 1080p", "http://site/dl/2.torrent?a=1&b=2"));
        assert_eq!(items[0].published, "Thu, 17 Dec 2026 20:00:00 GMT");
        assert!(items[1].link.starts_with("magnet:") && items[1].id == items[1].link);

        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom"><title>Atom feed</title>
            <entry><title>Release one</title><id>urn:1</id><updated>2026-12-17T20:00:00Z</updated>
              <link rel="alternate" href="http://site/page/1"/><link rel="enclosure" href="http://site/dl/1.torrent"/></entry>
            <entry><title>Release two</title><id>urn:2</id><link href="http://site/dl/2.torrent"/></entry></feed>"#;
        let (name, items) = parse_feed(atom);
        assert_eq!(name.as_deref(), Some("Atom feed"));
        assert_eq!(items.iter().map(|i| i.link.as_str()).collect::<Vec<_>>(), ["http://site/dl/1.torrent", "http://site/dl/2.torrent"]);
        assert_eq!(items[0].id, "urn:1");
        assert_eq!(parse_feed("<html>not a feed</html>").1, []);
    }

    #[test]
    fn rules_match_titles() {
        let rule = |must: &str, not: &str| Rule { name: "r".into(), enabled: true, must_contain: must.into(), must_not_contain: not.into(), ..Rule::default() };
        let title = "Some.Show.S02E05.1080p.WEB.x264-GROUP";
        assert!(rule("", "").matches("f", title));
        assert!(rule("some.show 1080p", "").matches("f", title));
        assert!(!rule("some.show 2160p", "").matches("f", title));
        assert!(rule("some.show 2160p | s02e05", "").matches("f", title));
        assert!(rule("S02E??", "").matches("f", title) && !rule("S03E??", "").matches("f", title));
        assert!(rule("some*1080p", "").matches("f", title) && !rule("1080p*some", "").matches("f", title));
        assert!(!rule("show", "x264").matches("f", title));
        assert!(!rule("show", "cam | web x264").matches("f", title));
        assert!(rule("show", "cam | web x265").matches("f", title));
        assert!(rule("show", " | ").matches("f", title), "empty alternatives exclude nothing");

        let mut r = rule("show", "");
        r.feeds = vec!["http://a".into()];
        assert!(r.matches("http://a", title) && !r.matches("http://b", title));
        r.enabled = false;
        assert!(!r.matches("http://a", title));
    }
}
