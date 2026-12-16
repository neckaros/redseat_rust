//! gallery-dl's list of supported sites (`docs/supportedsites.md` in its repository),
//! parsed into [`GalleryDlSite`]s, kept in memory for the server, and what the server
//! builds from a site: the link of a person's profile, the site of a link.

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

/// The site a link is on, by its host: one of the site's domains or a subdomain of it
/// (`www.` aside).
pub fn site_for_url(url: &str) -> Option<GalleryDlSite> {
    let host = url_host(url)?;
    sites()?
        .iter()
        .find(|site| site_has_host(site, &host))
        .cloned()
}

/// Whether the link's host is one of the site's.
pub fn site_has_url(site: &GalleryDlSite, url: &str) -> bool {
    url_host(url).is_some_and(|host| site_has_host(site, &host))
}

fn site_has_host(site: &GalleryDlSite, host: &str) -> bool {
    let host = base_host(host);
    site.domains
        .iter()
        .filter_map(|domain| url_host(domain))
        .any(|domain| {
            let domain = base_host(&domain);
            host == domain || host.ends_with(&format!(".{domain}"))
        })
}

/// The lower-case host of a link.
pub fn url_host(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()?
        .host_str()
        .map(|host| host.to_lowercase())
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

/// The link of a profile on the site: an id that is already a link as it is, else the
/// site's profile page (its "User Profiles" example, else "Creators", else "Media
/// Files") with the id in place of its one placeholder. `None` when the site has no
/// such page with a single placeholder (one taking two values is skipped).
pub fn profile_url(site: &GalleryDlSite, id: &str) -> Option<String> {
    let id = id.trim();
    if id.starts_with("https://") || id.starts_with("http://") {
        return Some(id.to_string());
    }
    let id = id.trim_start_matches('@');
    if id.is_empty() {
        return None;
    }
    PROFILE_PAGES.iter().find_map(|label| {
        let example = &site
            .capabilities
            .iter()
            .find(|capability| capability.label == *label)?
            .example;
        let placeholders: Vec<_> = PLACEHOLDER.find_iter(example).collect();
        match placeholders.as_slice() {
            [one] if PROFILE_PLACEHOLDERS.contains(&one.as_str()) => Some(format!(
                "{}{}{}",
                &example[..one.start()],
                id,
                &example[one.end()..]
            )),
            _ => None,
        }
    })
}

/// The person's profile link on the site: their social link whose platform is the
/// site's category (`x` is `twitter`), post links aside.
pub fn profile_link<'a>(site: &GalleryDlSite, socials: &'a [RsLink]) -> Option<&'a RsLink> {
    socials.iter().find(|link| {
        link.kind != Some(RsLinkType::Post) && platform_category(&link.platform) == site.category
    })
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

/// Parses gallery-dl's `supportedsites.md`, an HTML table: one row per site (Site,
/// URL, Capabilities, Authentication). Group rows (one cell) and rows without a root
/// URL are skipped; a category listed twice keeps its first row.
pub fn parse_supported_sites(html: &str) -> Vec<GalleryDlSite> {
    let mut sites: Vec<GalleryDlSite> = vec![];
    for row in ROW.captures_iter(html) {
        let category = row[1].trim().to_string();
        let cells: Vec<_> = CELL.captures_iter(&row[2]).collect();
        if category.is_empty() || cells.len() != 4 || cells.iter().any(|c| c[1].contains("colspan"))
        {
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
<tr id="patreon" title="patreon">
    <td>Patreon</td>
    <td>https://www.patreon.com/</td>
    <td><span title="https://www.patreon.com/c/USER">Creators</span> |
        <span title="https://www.patreon.com/home">User Profiles</span></td>
    <td><a href="https://codeberg.org/mikf/gallery-dl#cookies">Cookies</a></td>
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
        // The group row and the row without a URL are skipped.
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
                "patreon"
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
        // An id already a link is used as it is.
        assert_eq!(
            profile_url(&parsed("twitter"), "https://x.com/other").as_deref(),
            Some("https://x.com/other")
        );
        // A profile taking two values is skipped.
        assert_eq!(profile_url(&parsed("creators"), "12"), None);
    }

    #[test]
    fn finds_the_profile_link_of_a_person() {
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
        ];
        assert_eq!(
            profile_link(&parsed("twitter"), &socials).unwrap().id,
            "someone"
        );
        assert_eq!(
            profile_link(&parsed("instagram"), &socials).unwrap().id,
            "someone"
        );
        assert!(profile_link(&parsed("bluesky"), &socials).is_none());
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
    }
}
