use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct GroupKey {
    pub app_id: String,
    pub sub_app: Option<String>,
}
impl GroupKey {
    pub fn new(app_id: impl Into<String>, sub_app: Option<String>) -> Self {
        Self {
            app_id: app_id.into(),
            sub_app,
        }
    }
    pub fn parse(value: &str) -> Self {
        match value.split_once('|') {
            Some((app, sub)) => Self::new(app, Some(sub.into())),
            None => Self::new(value, None),
        }
    }
}
impl fmt::Display for GroupKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.app_id)?;
        if let Some(sub) = &self.sub_app {
            write!(f, "|{sub}")?;
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub id: u32,
    pub app_id: String,
    pub app_name: String,
    pub title: String,
    pub body: String,
    pub created: i64,
    pub group_key: GroupKey,
    pub group_by_sender: bool,
    pub sender: Option<String>,
    pub picture: Option<Vec<u8>>,
    pub notifier: Option<String>,
}
impl Notice {
    pub fn new(
        id: u32,
        app_id: impl Into<String>,
        app_name: impl Into<String>,
        title: impl Into<String>,
        body: impl Into<String>,
        created: i64,
        group_key: GroupKey,
    ) -> Self {
        Self {
            id,
            app_id: app_id.into(),
            app_name: app_name.into(),
            title: title.into(),
            body: body.into(),
            created,
            group_key,
            ..Self::default()
        }
    }
    pub fn group_key(&self) -> String {
        self.group_key.to_string()
    }
    pub fn is_filler(&self) -> bool {
        let text = if self.body.is_empty() {
            &self.title
        } else {
            &self.body
        };
        let text = text.trim();
        text.eq_ignore_ascii_case("You have unseen notifications.")
            || text.eq_ignore_ascii_case("You have unseen notifications")
    }
}
pub const EDGE_PACKAGE: &str = "Microsoft.MicrosoftEdge.Stable_8wekyb3d8bbwe";
pub const EDGE_AUMID: &str = "Microsoft.MicrosoftEdge.Stable_8wekyb3d8bbwe!App";
// C# Core/Notices/NoticeNormalizer.cs:57, SiteTimeTolerance, in milliseconds.
pub const SITE_TIME_TOLERANCE: i64 = 1_500;
/// Sites whose installed web app has its own name, the name its rules and Start-menu entry use. Any other site is
/// named by its host ("mail.zoho.com"). `RuleBook::known_chat_app` names the same two.
const NAMED_SITES: &[(&str, &str)] = &[
    ("messages.google.com", "Messages"),
    ("instagram.com", "Instagram"),
];
pub fn normalize(
    id: u32,
    app_id: &str,
    display_name: Option<&str>,
    texts: &[&str],
    created: i64,
) -> Notice {
    let lines: Vec<&str> = texts
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .collect();
    let app_name = display_name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(app_id);
    Notice::new(
        id,
        app_id,
        app_name,
        lines.first().copied().unwrap_or(""),
        lines.iter().skip(1).copied().collect::<Vec<_>>().join("\n"),
        created,
        GroupKey::new(app_id, None),
    )
}
/// The host of an Edge site notifier (`<Edge package>!https://mail.zoho.com/`), or `None` for Edge's own
/// notifier (`!App`) and anything that isn't Edge.
pub fn site_host(notifier: &str) -> Option<&str> {
    let prefix = format!("{EDGE_PACKAGE}!");
    let url = notifier
        .get(..prefix.len())
        .filter(|p| p.eq_ignore_ascii_case(&prefix))
        .map(|_| &notifier[prefix.len()..])?;
    let (_, rest) = url.split_once("://")?;
    let host = rest.split(['/', '?', '#', ':']).next()?;
    (!host.is_empty()).then_some(host)
}
/// What an Edge site is called in the tray list, on its cards, and in its rule key (`<Edge>!App|<name>`): the web
/// app's name for the sites in `NAMED_SITES`, otherwise the host without "www.". It depends only on the notifier, so
/// every toast from one site lands in one group whatever its text says.
pub fn site_name(notifier: &str) -> Option<String> {
    let host = site_host(notifier)?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    Some(
        NAMED_SITES
            .iter()
            .find(|(site, _)| *site == host)
            .map_or_else(|| host.to_string(), |(_, name)| name.to_string()),
    )
}
/// Files an Edge toast under its site, named by `site_name`. Edge's toast text is the page's own: the title (for
/// Google Messages and web mail, the sender), the message, and an attribution line with the origin. The title stays
/// the card's title, since the sender is what a chat card groups by, unless it only repeats the site's name, as
/// Instagram's does; a last line that is only the origin is dropped, since the card's header already names the site.
pub fn with_site(mut notice: Notice, notifier: &str) -> Notice {
    let (Some(host), Some(site)) = (site_host(notifier), site_name(notifier)) else {
        return notice;
    };
    let mut lines: Vec<String> = [&notice.title, &notice.body]
        .into_iter()
        .flat_map(|text| text.lines())
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    if lines.len() > 1 && lines[0].eq_ignore_ascii_case(&site) {
        lines.remove(0);
    }
    if lines.len() > 1 && lines.last().is_some_and(|line| is_origin(line, host)) {
        lines.pop();
    }
    notice.title = lines.first().cloned().unwrap_or_default();
    notice.body = lines.iter().skip(1).cloned().collect::<Vec<_>>().join("\n");
    notice.app_name = site.clone();
    notice.group_key = GroupKey::new(&notice.app_id, Some(site));
    notice
}
/// Whether `line` is Chromium's attribution for `host`: the origin without its scheme, sometimes shortened to the
/// registrable domain (chromium `notification_template_builder.cc`, `FormatOrigin`).
fn is_origin(line: &str, host: &str) -> bool {
    let line = line.to_ascii_lowercase();
    let line = line
        .strip_prefix("https://")
        .or_else(|| line.strip_prefix("http://"))
        .unwrap_or(&line)
        .trim_end_matches('/');
    let host = host.to_ascii_lowercase();
    line.contains('.') && (line == host || host.ends_with(&format!(".{line}")))
}
pub fn with_sender(mut notice: Notice) -> Notice {
    let mut title = notice.title.trim();
    // Equivalent to the source's trailing suffix: whitespace, bullet, whitespace, digits, and " new".
    if let Some((name, count)) = title.rsplit_once('•')
        && let Some(digits) = count.trim_start().strip_suffix(" new")
        && !digits.is_empty()
        && digits.chars().all(|c| c.is_numeric())
    {
        title = name.trim_end();
    }
    notice.sender = if !title.is_empty() && !notice.body.is_empty() && !notice.is_filler() {
        Some(title.into())
    } else {
        None
    };
    notice
}
pub fn site_at<'a>(
    sites: impl IntoIterator<Item = (&'a str, i64)>,
    created: i64,
) -> Option<String> {
    let mut close = sites
        .into_iter()
        .filter(|(_, time)| (*time as i128 - created as i128).abs() <= SITE_TIME_TOLERANCE as i128);
    let first = close.next()?;
    if close.next().is_some() {
        None
    } else {
        Some(first.0.into())
    }
}
