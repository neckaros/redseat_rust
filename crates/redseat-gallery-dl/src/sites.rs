//! gallery-dl's list of supported sites (`docs/supportedsites.md` in its repository),
//! parsed into [`GalleryDlSite`]s, kept in memory for the server, and what the server
//! builds from a site: the link of a person's profile, the site of a link.

use std::borrow::Cow;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock, RwLock};

use regex::Regex;
use rs_plugin_common_interfaces::{
    domain::gallery_dl::{GalleryDlCapability, GalleryDlLogin, GalleryDlSite},
    url::{RsLink, RsLinkType},
};

/// The sites gallery-dl reads, once known (saved beside the binary, refreshed with it).
static SITES: RwLock<Option<Arc<Vec<GalleryDlSite>>>> = RwLock::new(None);

/// The list of sites, `None` until it was downloaded once.
pub fn sites() -> Option<Arc<Vec<GalleryDlSite>>> {
    SITES.read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn set_sites(sites: Vec<GalleryDlSite>) {
    *SITES.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(sites));
}

/// The site of this category.
pub fn site(category: &str) -> Option<GalleryDlSite> {
    sites()?
        .iter()
        .find(|site| site.category == category)
        .cloned()
}

/// The site a link is on (see [`site_in`]).
pub fn site_for_url(url: &str) -> Option<GalleryDlSite> {
    site_in(&sites()?, url).cloned()
}

/// The site of the list a link is on: one of the site's domains (see
/// [`site_has_url`]), the most specific when several are (a domain with a path before
/// its root).
pub fn site_in<'a>(sites: &'a [GalleryDlSite], url: &str) -> Option<&'a GalleryDlSite> {
    let url = reqwest::Url::parse(url).ok()?;
    let mut best: Option<(&GalleryDlSite, usize)> = None;
    for site in sites {
        if let Some(length) = matching_domain(site, &url)
            && best.is_none_or(|(_, best)| length > best)
        {
            best = Some((site, length));
        }
    }
    best.map(|(site, _)| site)
}

/// Whether the link is on one of the site's domains: its host is the domain's or a
/// subdomain of it (`www.` aside), and when the domain has a path (a site at
/// `https://www.pixiv.net/novel`), the link's path starts with it.
pub fn site_has_url(site: &GalleryDlSite, url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .is_some_and(|url| matching_domain(site, &url).is_some())
}

/// The length of the path of the site's domain the link is on, if any.
fn matching_domain(site: &GalleryDlSite, url: &reqwest::Url) -> Option<usize> {
    let host = web_host(url)?;
    let host = base_host(&host);
    let path = url.path();
    site.domains
        .iter()
        .filter_map(|domain| reqwest::Url::parse(domain).ok())
        .filter_map(|domain| {
            let domain_host = web_host(&domain)?;
            let domain_host = base_host(&domain_host);
            let on_host = host == domain_host || host.ends_with(&format!(".{domain_host}"));
            let root = domain.path().trim_end_matches('/');
            let on_path = root.is_empty()
                || path == root
                || path
                    .strip_prefix(root)
                    .is_some_and(|rest| rest.starts_with('/'));
            (on_host && on_path).then_some(root.len())
        })
        .max()
}

/// The lower-case host of an http or https link.
pub fn url_host(url: &str) -> Option<String> {
    web_host(&reqwest::Url::parse(url).ok()?)
}

fn web_host(url: &reqwest::Url) -> Option<String> {
    matches!(url.scheme(), "http" | "https")
        .then(|| url.host_str().map(str::to_lowercase))
        .flatten()
}

/// A host without its `www.`.
pub fn base_host(host: &str) -> &str {
    host.strip_prefix("www.").unwrap_or(host)
}

// region: profile links

/// What gallery-dl reads as a person's posts, in order of preference.
const PROFILE_PAGES: [&str; 3] = ["User Profiles", "Creators", "Media Files"];
/// The words an example URL has where a profile's id goes.
const PROFILE_PLACEHOLDERS: [&str; 7] = [
    "USERNAME", "USER", "HANDLE", "NAME", "MODEL", "BLOG", "12345",
];

static PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Z][A-Z0-9_]+|12345").expect("placeholder regex"));

/// Characters a profile id never has: it goes into a link of the site.
const NOT_IN_ID: [char; 6] = ['/', '?', '#', '@', ':', '\\'];

/// The link of a profile on the site: an id that is already a link of the site as it
/// is, else the site's profile page (its "User Profiles" example, else "Creators",
/// else "Media Files") with the id in place of its one placeholder. `None` when the
/// link would not be one of the site's, the id has a character of a link (`/ ? # @ :
/// \` or a space; a leading `@` aside), or the site has no such page with a single
/// placeholder (one taking two values is skipped).
pub fn profile_url(site: &GalleryDlSite, id: &str) -> Option<String> {
    let id = id.trim();
    if id.starts_with("https://") || id.starts_with("http://") {
        return site_has_url(site, id).then(|| id.to_string());
    }
    let id = id.trim_start_matches('@');
    if id.is_empty()
        || id
            .chars()
            .any(|c| c.is_whitespace() || NOT_IN_ID.contains(&c))
    {
        return None;
    }
    let (before, _, after) = profile_page(site, &PROFILE_PAGES)?;
    let url = format!("{before}{id}{after}");
    site_has_url(site, &url).then_some(url)
}

/// The example of the site's profiles, as [`profile_id`] reads them: its "User
/// Profiles" page, else "Creators", with a single placeholder.
pub fn profile_example(site: &GalleryDlSite) -> Option<String> {
    let (before, placeholder, after) = profile_page(site, &PROFILE_PAGES[..2])?;
    Some(format!("{before}{placeholder}{after}"))
}

/// What comes before the id in the link of a profile, its placeholder, and what comes
/// after: the example of the first of these pages the site has with a single placeholder.
fn profile_page<'a>(
    site: &'a GalleryDlSite,
    pages: &[&str],
) -> Option<(&'a str, &'a str, &'a str)> {
    pages.iter().find_map(|label| {
        let example = &(site.capabilities.iter())
            .find(|capability| capability.label == *label)?
            .example;
        let placeholders: Vec<_> = PLACEHOLDER.find_iter(example).collect();
        match placeholders.as_slice() {
            [one] if PROFILE_PLACEHOLDERS.contains(&one.as_str()) => {
                Some((&example[..one.start()], one.as_str(), &example[one.end()..]))
            }
            _ => None,
        }
    })
}

/// Pages of a site at the place of a profile that its examples don't name.
const NOT_PROFILES: [&str; 24] = [
    "about",
    "account",
    "accounts",
    "categories",
    "contact",
    "explore",
    "groups",
    "hashtag",
    "help",
    "home",
    "login",
    "messages",
    "notifications",
    "photo",
    "photos",
    "register",
    "search",
    "settings",
    "share",
    "signup",
    "tag",
    "tags",
    "video",
    "watch",
];

/// The parameters apps add to the link of a profile they share. A link with another one
/// may be a page that isn't what its path says.
const SHARING_PARAMETERS: [&str; 20] = [
    "_d",
    "_r",
    "_t",
    "fbclid",
    "hl",
    "igsh",
    "igshid",
    "is_from_webapp",
    "lang",
    "mibextid",
    "ref",
    "ref_src",
    "ref_url",
    "s",
    "sender_device",
    "share_id",
    "si",
    "t",
    "web_id",
    "xmt",
];

/// The id in the link of a profile on the site, the reverse of [`profile_url`]: the link
/// is on the host and has the path of the site's "User Profiles" example (else
/// "Creators"). It takes the place of the link, so in doubt it is none: an id of other
/// characters than letters, digits, `.`, `_`, `-` and `~`, or not a number where the
/// example has one, another page of the site, a parameter that isn't for sharing.
/// `any_host`: the link's host is not compared with the example's (gallery-dl reads it
/// as the site).
fn profile_id(site: &GalleryDlSite, url: &str, any_host: bool) -> Option<String> {
    let (before, placeholder, after) = profile_page(site, &PROFILE_PAGES[..2])?;
    let before = reqwest::Url::parse(before).ok()?;
    let url = reqwest::Url::parse(url).ok()?;
    let is_shared = |(name, _): (Cow<str>, Cow<str>)| {
        name.starts_with("utm_") || SHARING_PARAMETERS.contains(&name.as_ref())
    };
    if before.query().is_some()
        || (!any_host && profile_host(&web_host(&url)?) != profile_host(&web_host(&before)?))
        || !url.query_pairs().all(is_shared)
    {
        return None;
    }
    let id = (url.path().trim_end_matches('/'))
        .strip_prefix(before.path())?
        .strip_suffix(after.trim_end_matches('/'))?;
    let is_id = match placeholder {
        "12345" => id.bytes().all(|b| b.is_ascii_digit()),
        _ => (id.bytes()).all(|b| b.is_ascii_alphanumeric() || b"._-~".contains(&b)),
    };
    let lower = id.to_lowercase();
    let is_file = [".php", ".jsp", ".asp", ".aspx", ".htm", ".html"]
        .iter()
        .any(|extension| lower.ends_with(extension));
    let is_page =
        is_file || NOT_PROFILES.contains(&lower.as_str()) || is_other_page(site, &before, &lower);
    (!id.is_empty() && is_id && !is_page).then(|| id.to_string())
}

/// The host of a site's profiles: Twitter's old one is the same site.
fn profile_host(host: &str) -> &str {
    match base_host(host) {
        "twitter.com" => "x.com",
        host => host,
    }
}

/// Whether an example of the site has another page at the place of a profile's id
/// (`/photos`, `/photo_12345`), `before` being what comes before it.
fn is_other_page(site: &GalleryDlSite, before: &reqwest::Url, id: &str) -> bool {
    site.capabilities.iter().any(|capability| {
        let Ok(example) = reqwest::Url::parse(&capability.example) else {
            return false;
        };
        let Some(rest) = example.path().strip_prefix(before.path()) else {
            return false;
        };
        let page = rest.split('/').next().unwrap_or_default();
        match PLACEHOLDER.find(page) {
            Some(placeholder) if placeholder.start() > 0 => {
                id.starts_with(&page[..placeholder.start()].to_lowercase())
            }
            Some(_) => false,
            None => page.to_lowercase() == id,
        }
    })
}

/// The account a link is the profile of, on a site gallery-dl reads.
pub fn account_link(url: &str) -> Option<RsLink> {
    account_link_in(&sites()?, url)
}

fn account_link_in(sites: &[GalleryDlSite], url: &str) -> Option<RsLink> {
    let site = site_in(sites, url)?;
    profile_link(site, url, false)
}

/// The account a link is the profile of on the site, whatever its domain: gallery-dl
/// reads it as the site (`matcher::account_link`).
pub fn account_link_on(site: &GalleryDlSite, url: &str) -> Option<RsLink> {
    profile_link(site, url, true)
}

fn profile_link(site: &GalleryDlSite, url: &str, any_host: bool) -> Option<RsLink> {
    Some(RsLink {
        platform: site.category.clone(),
        kind: Some(RsLinkType::Profile),
        id: profile_id(site, url, any_host)?,
        ..Default::default()
    })
}

/// Hashes what [`account_link`] reads: each site's domains and examples.
pub fn hash_profile_pages(hasher: &mut impl Hasher) {
    for site in sites().iter().flat_map(|sites| sites.iter()) {
        (&site.category, &site.domains).hash(hasher);
        for capability in &site.capabilities {
            (&capability.label, &capability.example).hash(hasher);
        }
    }
}

/// Whether a link is an account, not a post or a file.
fn is_account(link: &RsLink) -> bool {
    matches!(
        link.kind,
        None | Some(RsLinkType::Profile | RsLinkType::Other)
    )
}

/// The address of an account on a site gallery-dl reads.
pub fn account_url(link: &RsLink) -> Option<String> {
    let site = site(&platform_category(&link.platform)).filter(|_| is_account(link))?;
    profile_url(&site, &link.id)
}

/// Whether two links are one account, whichever way each is written: the case, `x` for
/// `twitter`, a leading `@`, its address for its id.
pub fn same_account(a: &RsLink, b: &RsLink) -> bool {
    account_key(a).is_some_and(|key| account_key(b) == Some(key))
}

/// What one account's links all have, whichever way each is written ([`same_account`]):
/// its site's category and its id in lower case. `None` for a link of a post or a file,
/// a plain link (`link`: its id is an address, an account only once read as one, see
/// `person_links.rs`), or without an id.
pub fn account_key(link: &RsLink) -> Option<(String, String)> {
    let platform = platform_category(&link.platform);
    if !is_account(link) || platform.is_empty() || platform == "link" {
        return None;
    }
    let id = account_link(&link.id).map_or_else(|| link.id.clone(), |account| account.id);
    let id = id.trim().trim_start_matches('@').to_lowercase();
    (!id.is_empty()).then_some((platform, id))
}

/// The person's profiles on the site, one for each of their accounts ([`profile_url`]):
/// their social links whose platform is the site's category (`x` is `twitter`), links of
/// a post or a file aside. An account written in two ways (its name, its link) is one.
pub fn profile_urls(site: &GalleryDlSite, socials: &[RsLink]) -> Vec<String> {
    let mut accounts = HashSet::new();
    (socials.iter())
        .filter(|link| is_account(link) && platform_category(&link.platform) == site.category)
        .filter_map(|link| profile_url(site, &link.id))
        .filter(|url| accounts.insert(account_of(site, url)))
        .collect()
}

/// What tells an account's link from another's: its path, after its host when that isn't
/// one of the site's domains itself (a blog at `name.site.example`).
fn account_of(site: &GalleryDlSite, url: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return url.to_string();
    };
    let host = web_host(&parsed).unwrap_or_default();
    let is_site = is_site_host(site, &host);
    let host = base_host(&host);
    let path = parsed.path().trim_end_matches('/').to_lowercase();
    let query = parsed.query().unwrap_or_default();
    format!("{}{path}?{query}", if is_site { "" } else { host })
}

/// Whether a host is one of the site's domains itself (`www.` aside), not under it.
fn is_site_host(site: &GalleryDlSite, host: &str) -> bool {
    (site.domains.iter())
        .filter_map(|domain| url_host(domain))
        .any(|domain| base_host(&domain) == base_host(host))
}

/// The gallery-dl category of a social link's platform.
pub fn platform_category(platform: &str) -> String {
    let platform = platform.trim().to_lowercase();
    match platform.as_str() {
        "x" => "twitter".to_string(),
        _ => platform,
    }
}

// endregion: profile links

// region: parsing

static ROW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)<tr id="([^"]*)"[^>]*>(.*?)</tr>"#).expect("row regex"));
static CELL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<td([^>]*)>(.*?)</td>").expect("cell regex"));
static SPAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)<span title="([^"]*)">(.*?)</span>"#).expect("span regex"));
static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]*>").expect("tag regex"));
static HREF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"href="([^"]*)""#).expect("href regex"));
static BR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<br\s*/?>").expect("br regex"));

/// The group of gallery-dl's link shorteners (bit.ly, t.co): they only redirect, they
/// are no site to read.
const SHORTENERS_GROUP: &str = "urlshortener";

/// Parses gallery-dl's `supportedsites.md`, an HTML table: one row per site (Site,
/// URL, Capabilities, Authentication). Skipped: group rows (one cell, the instances of
/// a kind of site follow, until the next group row), the link shorteners' group, rows
/// without a root URL or with a category not [`valid_category`]; a category listed
/// twice keeps its first row.
pub fn parse_supported_sites(html: &str) -> Vec<GalleryDlSite> {
    let mut sites: Vec<GalleryDlSite> = vec![];
    let mut group = String::new();
    for row in ROW.captures_iter(html) {
        let category = row[1].trim().to_string();
        let cells: Vec<_> = CELL.captures_iter(&row[2]).collect();
        if cells.iter().any(|c| c[1].contains("colspan")) {
            group = category;
            continue;
        }
        if group == SHORTENERS_GROUP || !valid_category(&category) || cells.len() != 4 {
            continue;
        }
        let domains: Vec<String> = BR
            .split(&cells[1][2])
            .map(text)
            .filter(|domain| domain.starts_with("http"))
            .collect();
        if domains.is_empty() || sites.iter().any(|site| site.category == category) {
            continue;
        }
        let capabilities = SPAN
            .captures_iter(&cells[2][2])
            .map(|span| GalleryDlCapability {
                label: text(&span[2]),
                example: decode(&span[1]),
            })
            .collect();
        let auth = &cells[3][2];
        let login = login_of(&text(auth));
        let credential_help = (login != GalleryDlLogin::None)
            .then(|| {
                known_credential_help(&category, &text(&cells[0][2]))
                    .or_else(|| HREF.captures(auth).map(|href| decode(&href[1])))
            })
            .flatten();
        sites.push(GalleryDlSite {
            name: text(&cells[0][2]),
            category,
            domains,
            capabilities,
            login,
            credential_help,
            plugin: None,
        });
    }
    sites
}

/// A category the server uses in file names and option keys: ASCII letters, digits,
/// `-`, `_` and `.` (`mastodon.social`), never `..`.
pub fn valid_category(category: &str) -> bool {
    !category.is_empty()
        && !category.contains("..")
        && category
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The credential of the site, from its Authentication cell.
fn login_of(auth: &str) -> GalleryDlLogin {
    match auth {
        "Supported" => GalleryDlLogin::Login,
        "Required" => GalleryDlLogin::LoginRequired,
        "Cookies" => GalleryDlLogin::Cookies,
        "OAuth" => GalleryDlLogin::OAuth,
        "API Key" => GalleryDlLogin::ApiKey,
        _ => GalleryDlLogin::None,
    }
}

/// What to tell the user about the credential of the sites we know.
fn known_credential_help(category: &str, name: &str) -> Option<String> {
    match category {
        "instagram" => Some(
            "Sign in with a secondary account, not your own: Instagram may flag an account \
             used by an app. Then the app reads the browser's cookies."
                .to_string(),
        ),
        "twitter" | "tiktok" | "patreon" => Some(format!(
            "Sign in to {name} in the browser, then the app reads its cookies."
        )),
        _ => None,
    }
}

/// A cell's text: tags removed, entities decoded, spaces trimmed.
fn text(html: &str) -> String {
    decode(&TAG.replace_all(html, ""))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn decode(html: &str) -> String {
    html.replace("&nbsp;", " ")
        .replace('\u{a0}', " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

// endregion: parsing

#[cfg(test)]
mod tests {
    use super::*;

    const FRAGMENT: &str = r#"
<tbody valign="top">
<tr id="500px" title="500px">
    <td>500px</td>
    <td>https://500px.com/</td>
    <td><span title="https://500px.com/photo/1a2B3">Photos | Videos</span> |
        <span title="https://500px.com/USER">User Profiles</span></td>
    <td></td>
</tr>
<tr id="bluesky" title="bluesky">
    <td>Bluesky</td>
    <td>https://bsky.app/</td>
    <td><span title="https://bsky.app/profile/HANDLE/media">Media Files</span> |
        <span title="https://bsky.app/profile/HANDLE/post/ID">Posts</span> |
        <span title="https://bsky.app/profile/HANDLE">User Profiles</span></td>
    <td>Supported</td>
</tr>
<tr id="instagram" title="instagram">
    <td>Instagram</td>
    <td>https://www.instagram.com/</td>
    <td><span title="https://www.instagram.com/p/abcdefg/">Posts</span> |
        <span title="https://www.instagram.com/USER/">User Profiles</span></td>
    <td><a href="https://codeberg.org/mikf/gallery-dl#cookies">Cookies</a></td>
</tr>
<tr id="reddit" title="reddit">
    <td>Reddit</td>
    <td>https://www.reddit.com/</td>
    <td><span title="https://www.reddit.com/user/USER/">User Profiles</span></td>
    <td><a href="https://codeberg.org/mikf/gallery-dl#oauth">OAuth</a></td>
</tr>
<tr id="twitter" title="twitter">
    <td>Twitter</td>
    <td>https://x.com/<br>https://twitter.com/</td>
    <td><span title="https://pbs.twimg.com/media/ABCDE?format=jpg&name=orig">individual Images</span> |
        <span title="https://x.com/USER/status/12345">Tweets</span> |
        <span title="https://x.com/USER">User Profiles</span></td>
    <td><a href="https://codeberg.org/mikf/gallery-dl#cookies">Cookies</a></td>
</tr>
<tr id="wallpapers" title="wallpapers">
    <td>Wallpapers</td>
    <td>https://wallpapers.example/</td>
    <td><span title="https://wallpapers.example/user/USER">User Profiles</span></td>
    <td><a href="https://gdl-org.github.io/docs/configuration.html#extractor-wallpapers-api-key">API&nbsp;Key</a></td>
</tr>
<tr id="keys" title="keys">
    <td>Keys</td>
    <td>https://keys.example/</td>
    <td><span title="https://keys.example/USER">User Profiles</span></td>
    <td>API Key</td>
</tr>
<tr id="creators" title="creators">
    <td>Creators</td>
    <td>https://creators.example/</td>
    <td><span title="https://creators.example/SERVICE/user/12345">User Profiles</span></td>
    <td>Required</td>
</tr>

<tr id="mastodon" title="mastodon">
    <td colspan="4"><strong>Mastodon Instances</strong></td>
</tr>
<tr id="" title="">
    <td></td>
    <td></td>
    <td><span title="a/ID">Albums</span></td>
    <td></td>
</tr>
<tr id="pixiv" title="pixiv">
    <td>pixiv</td>
    <td>https://www.pixiv.net/</td>
    <td><span title="https://www.pixiv.net/en/users/12345">User Profiles</span></td>
    <td></td>
</tr>
<tr id="pixiv-novel" title="pixiv-novel">
    <td>pixiv Novels</td>
    <td>https://www.pixiv.net/novel</td>
    <td><span title="https://www.pixiv.net/novel/show.php?id=12345">Novels</span></td>
    <td></td>
</tr>
<tr id="tumblr" title="tumblr">
    <td>Tumblr</td>
    <td>https://www.tumblr.com/</td>
    <td><span title="https://BLOG.tumblr.com/">User Profiles</span></td>
    <td></td>
</tr>
<tr id="../bad" title="bad">
    <td>Bad</td>
    <td>https://bad.example/</td>
    <td><span title="https://bad.example/USER">User Profiles</span></td>
    <td></td>
</tr>
<tr id="patreon" title="patreon">
    <td>Patreon</td>
    <td>https://www.patreon.com/</td>
    <td><span title="https://www.patreon.com/c/USER">Creators</span> |
        <span title="https://www.patreon.com/home">User Profiles</span></td>
    <td><a href="https://codeberg.org/mikf/gallery-dl#cookies">Cookies</a></td>
</tr>
<tr id="urlshortener" title="urlshortener">
    <td colspan="4"><strong>URL Shorteners</strong></td>
</tr>
<tr id="tco" title="tco">
    <td>Twitter t.co</td>
    <td>https://t.co/</td>
    <td><span title="https://t.co/abcde">Links</span></td>
    <td></td>
</tr>
<tr id="mastodon" title="mastodon">
    <td colspan="4"><strong>Mastodon Instances</strong></td>
</tr>
<tr id="mastodon.social" title="mastodon.social">
    <td>mastodon.social</td>
    <td>https://mastodon.social/</td>
    <td><span title="https://mastodon.social/@USER">User Profiles</span></td>
    <td></td>
</tr>
</tbody>"#;

    fn parsed(category: &str) -> GalleryDlSite {
        parse_supported_sites(FRAGMENT)
            .into_iter()
            .find(|site| site.category == category)
            .unwrap()
    }

    #[test]
    fn parses_the_sites_table() {
        let sites = parse_supported_sites(FRAGMENT);
        let categories: Vec<_> = sites.iter().map(|s| s.category.as_str()).collect();
        // Skipped: group rows, the row without a URL, the one with a bad category and
        // the link shorteners.
        assert_eq!(
            categories,
            [
                "500px",
                "bluesky",
                "instagram",
                "reddit",
                "twitter",
                "wallpapers",
                "keys",
                "creators",
                "pixiv",
                "pixiv-novel",
                "tumblr",
                "patreon",
                "mastodon.social"
            ]
        );

        let open = parsed("500px");
        assert_eq!(open.login, GalleryDlLogin::None);
        assert_eq!(open.credential_help, None);
        // A label with a `|` stays one capability.
        assert_eq!(open.capabilities[0].label, "Photos | Videos");

        let twitter = parsed("twitter");
        assert_eq!(twitter.name, "Twitter");
        assert_eq!(twitter.domains, ["https://x.com/", "https://twitter.com/"]);
        assert_eq!(twitter.login, GalleryDlLogin::Cookies);
        assert_eq!(
            twitter.capabilities[0].example,
            "https://pbs.twimg.com/media/ABCDE?format=jpg&name=orig"
        );
        assert_eq!(twitter.capabilities[2].label, "User Profiles");
        assert!(twitter.credential_help.unwrap().contains("Twitter"));

        assert_eq!(parsed("bluesky").login, GalleryDlLogin::Login);
        assert_eq!(parsed("creators").login, GalleryDlLogin::LoginRequired);
        let reddit = parsed("reddit");
        assert_eq!(reddit.login, GalleryDlLogin::OAuth);
        assert_eq!(
            reddit.credential_help.as_deref(),
            Some("https://codeberg.org/mikf/gallery-dl#oauth")
        );
        let wallpapers = parsed("wallpapers");
        assert_eq!(wallpapers.login, GalleryDlLogin::ApiKey);
        assert_eq!(
            wallpapers.credential_help.as_deref(),
            Some("https://gdl-org.github.io/docs/configuration.html#extractor-wallpapers-api-key")
        );
        let keys = parsed("keys");
        assert_eq!(keys.login, GalleryDlLogin::ApiKey);
        assert_eq!(keys.credential_help, None);
        assert!(
            parsed("instagram")
                .credential_help
                .unwrap()
                .contains("secondary account")
        );
    }

    #[test]
    fn builds_profile_links() {
        assert_eq!(
            profile_url(&parsed("instagram"), "someone").as_deref(),
            Some("https://www.instagram.com/someone/")
        );
        assert_eq!(
            profile_url(&parsed("bluesky"), "bsky.app").as_deref(),
            Some("https://bsky.app/profile/bsky.app")
        );
        assert_eq!(
            profile_url(&parsed("twitter"), "@someone").as_deref(),
            Some("https://x.com/someone")
        );
        // No placeholder in "User Profiles": the creators page.
        assert_eq!(
            profile_url(&parsed("patreon"), "someone").as_deref(),
            Some("https://www.patreon.com/c/someone")
        );
        // An id already a link of the site is used as it is, a link elsewhere never.
        assert_eq!(
            profile_url(&parsed("twitter"), "https://x.com/other").as_deref(),
            Some("https://x.com/other")
        );
        assert_eq!(
            profile_url(&parsed("twitter"), "https://evil.example/x.com"),
            None
        );
        // An id with a character of a link is refused, in a path or a host.
        for id in ["a/b", "a?b", "a#b", "a@b", "a:b", "a\\b", "a b"] {
            assert_eq!(profile_url(&parsed("twitter"), id), None, "{id}");
        }
        assert_eq!(
            profile_url(&parsed("tumblr"), "someone").as_deref(),
            Some("https://someone.tumblr.com/")
        );
        assert_eq!(profile_url(&parsed("tumblr"), "evil.example/"), None);
        assert_eq!(profile_url(&parsed("tumblr"), "evil.example#"), None);
        assert_eq!(
            profile_url(&parsed("mastodon.social"), "@someone").as_deref(),
            Some("https://mastodon.social/@someone")
        );
        // A profile taking two values is skipped.
        assert_eq!(profile_url(&parsed("creators"), "12"), None);
    }

    #[test]
    fn finds_the_profiles_of_a_person() {
        let socials = vec![
            RsLink {
                platform: "X".into(),
                kind: Some(RsLinkType::Post),
                id: "https://x.com/someone/status/1".into(),
                ..Default::default()
            },
            RsLink {
                platform: "instagram".into(),
                id: "someone".into(),
                ..Default::default()
            },
            RsLink {
                platform: "X".into(),
                id: "someone".into(),
                ..Default::default()
            },
            // Not a profile, the same account again, then another one.
            RsLink {
                platform: "instagram".into(),
                id: "some one".into(),
                ..Default::default()
            },
            RsLink {
                platform: "Instagram".into(),
                id: "@someone".into(),
                ..Default::default()
            },
            RsLink {
                platform: "instagram".into(),
                id: "someone.else".into(),
                ..Default::default()
            },
        ];
        let urls = |category: &str| {
            let site = parsed(category);
            let expected = |id: &str| profile_url(&site, id).unwrap();
            (
                profile_urls(&site, &socials),
                [expected("someone"), expected("someone.else")],
            )
        };
        let (found, [first, _]) = urls("twitter");
        assert_eq!(found, [first]);
        let (found, both) = urls("instagram");
        assert_eq!(found, both);

        // One account written in several ways, and a video: not read again.
        let link = |id: &str, kind| RsLink {
            platform: "twitter".into(),
            kind,
            id: id.into(),
            ..Default::default()
        };
        let links = [
            link("someone", Some(RsLinkType::Profile)),
            link("https://twitter.com/Someone/", None),
            link("https://www.x.com/someone", Some(RsLinkType::Other)),
            link("https://x.com/someone/status/1", Some(RsLinkType::Video)),
            link("https://x.com/else", None),
        ];
        let site = parsed("twitter");
        let someone = profile_url(&site, "someone").unwrap();
        let expected = [someone, "https://x.com/else".to_string()];
        assert_eq!(profile_urls(&site, &links), expected);
        // Blogs at their own host.
        let site = parsed("tumblr");
        assert_ne!(
            account_of(&site, "https://a.tumblr.com/"),
            account_of(&site, "https://b.tumblr.com/")
        );
        assert!(profile_urls(&parsed("bluesky"), &socials).is_empty());
    }

    #[test]
    fn a_plain_link_to_a_profile_is_an_account() {
        let mut sites = parse_supported_sites(FRAGMENT);
        let mut tiktok = parsed("twitter");
        tiktok.category = "tiktok".into();
        tiktok.domains = vec!["https://www.tiktok.com/".into()];
        tiktok.capabilities = vec![GalleryDlCapability {
            label: "User Profiles".into(),
            example: "https://www.tiktok.com/@USER".into(),
        }];
        sites.push(tiktok);
        let account = |url: &str| account_link_in(&sites, url).map(|l| (l.platform, l.id));
        let found = |platform: &str, id: &str| Some((platform.to_string(), id.to_string()));
        for url in [
            "https://www.tiktok.com/@some.one",
            "https://tiktok.com/@some.one/",
            "https://www.tiktok.com/@some.one?_t=8pM&_r=1",
        ] {
            assert_eq!(account(url), found("tiktok", "some.one"), "{url}");
        }
        assert_eq!(account("https://twitter.com/one"), found("twitter", "one"));
        let instagram = "https://www.instagram.com/one/?igsh=a";
        assert_eq!(account(instagram), found("instagram", "one"));
        for url in [
            "https://www.tiktok.com/@some.one/video/123",
            "https://www.tiktok.com/explore",
            "https://vm.tiktok.com/@some.one",
            "https://x.com/",
            "https://x.com/one/status/1",
            "https://x.com/profile.php?id=1",
            "https://x.com/Search.jsp",
            // A parameter that isn't for sharing, another page of the site.
            "https://x.com/photo/?fbid=1",
            "https://x.com/one?page=2",
            "https://x.com/search",
            // Not an id.
            "https://x.com/https://x.com/one",
            "https://x.com/@one",
            "https://x.com/one%2Fstatus%2F1",
            "https://site.example/one",
            "one",
        ] {
            assert_eq!(account(url), None, "{url}");
        }

        // The profiles on another host than the site's, a number for an id, and pages the
        // examples name.
        let site = |domains: &[&str], examples: &[(&str, &str)]| GalleryDlSite {
            domains: domains.iter().map(|domain| domain.to_string()).collect(),
            capabilities: (examples.iter())
                .map(|(label, example)| GalleryDlCapability {
                    label: label.to_string(),
                    example: example.to_string(),
                })
                .collect(),
            ..parsed("twitter")
        };
        let id = |site: &GalleryDlSite, url: &str| profile_id(site, url, false);
        let logs = site(
            &["https://www.site.example/", "https://www.other.example/"],
            &[("User Profiles", "https://log.site.example/USER")],
        );
        let one = Some("one".to_string());
        assert_eq!(id(&logs, "https://log.site.example/one"), one);
        assert_eq!(id(&logs, "https://www.site.example/one"), None);
        assert_eq!(id(&logs, "https://www.other.example/one"), None);
        // Read as the site by gallery-dl: any host, the example's path.
        assert_eq!(profile_id(&logs, "https://mirror.example/one", true), one);
        assert_eq!(
            profile_id(&logs, "https://mirror.example/a/one", true),
            None
        );
        let root = "https://site.example/";
        let numbers = site(&[root], &[("User Profiles", "https://site.example/12345/")]);
        assert_eq!(id(&numbers, "https://site.example/7/"), Some("7".into()));
        assert_eq!(id(&numbers, "https://site.example/one/"), None);
        let pages = [
            ("Genres", "https://site.example/genre_12345/"),
            ("Artworks", "https://site.example/artwork/ABC"),
            ("Likes", "https://site.example/USER/likes"),
            ("User Profiles", "https://site.example/USER"),
        ];
        let pages = site(&[root], &pages);
        assert_eq!(id(&pages, "https://site.example/one"), one);
        assert_eq!(id(&pages, "https://site.example/genre_7/"), None);
        assert_eq!(id(&pages, "https://site.example/Artwork"), None);
    }

    #[test]
    fn an_account_is_one_however_it_is_written() {
        let link = |platform: &str, id: &str, kind| RsLink {
            platform: platform.into(),
            id: id.into(),
            kind,
            ..Default::default()
        };
        let one = link("twitter", "one", Some(RsLinkType::Profile));
        assert!(same_account(&one, &link("X", "@One", None)));
        assert!(same_account(
            &one,
            &link("twitter", "one", Some(RsLinkType::Other))
        ));
        assert!(!same_account(
            &one,
            &link("twitter", "one", Some(RsLinkType::Post))
        ));
        assert!(!same_account(&one, &link("twitter", "two", None)));
        assert!(!same_account(&one, &link("instagram", "one", None)));
    }

    #[test]
    fn matches_a_link_to_its_site() {
        let twitter = parsed("twitter");
        assert!(site_has_url(&twitter, "https://twitter.com/someone"));
        assert!(site_has_url(&twitter, "https://mobile.x.com/someone"));
        assert!(!site_has_url(&twitter, "https://pbs.twimg.com/media/a.jpg"));
        assert!(!site_has_url(&twitter, "https://notx.com/a"));
        let instagram = parsed("instagram");
        assert!(site_has_url(&instagram, "https://instagram.com/p/a/"));
        assert!(site_has_url(&instagram, "https://www.instagram.com/p/a/"));
        assert!(!site_has_url(&instagram, "ftp://www.instagram.com/p/a/"));

        // A domain with a path: the link's path starts with it.
        let novel = parsed("pixiv-novel");
        assert!(site_has_url(&novel, "https://www.pixiv.net/novel"));
        assert!(site_has_url(
            &novel,
            "https://www.pixiv.net/novel/show.php?id=1"
        ));
        assert!(!site_has_url(&novel, "https://www.pixiv.net/novels/1"));
        assert!(!site_has_url(&novel, "https://www.pixiv.net/en/users/1"));
        assert!(site_has_url(
            &parsed("pixiv"),
            "https://www.pixiv.net/novel/show.php?id=1"
        ));
    }

    #[test]
    fn the_site_of_a_link_is_the_most_specific() {
        let sites = parse_supported_sites(FRAGMENT);
        let category = |url: &str| site_in(&sites, url).map(|site| site.category.clone());
        assert_eq!(
            category("https://www.pixiv.net/novel/show.php?id=1").as_deref(),
            Some("pixiv-novel")
        );
        assert_eq!(
            category("https://www.pixiv.net/en/users/1").as_deref(),
            Some("pixiv")
        );
        // Link shorteners are no site.
        assert_eq!(category("https://t.co/abcde"), None);
        assert_eq!(category("https://unknown.example/a"), None);
    }

    #[test]
    fn valid_categories() {
        for category in [
            "twitter",
            "mastodon.social",
            "gelbooru_v02",
            "2ch-hk",
            "E621",
        ] {
            assert!(valid_category(category), "{category}");
        }
        for category in ["", "..", "a..b", "../x", "a/b", "a b", "a\\b", "\u{e9}"] {
            assert!(!valid_category(category), "{category}");
        }
    }
}
