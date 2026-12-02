//! The public site. On a `site:website` host the platform hands every path to `/_site/{path}`
//! with the site's own origin (`x-ferrum-site-origin`, never the caller's); the pages are rendered
//! here, on the server, with no script:
//!
//! * `/`: the home page the settings name, else the latest posts;
//! * `/blog`: the posts, newest first; `/{slug}`: a published page or post, its text then its blocks;
//! * an address no page has: the redirect from it, one step, else not found;
//! * `/sitemap.xml`, `/robots.txt`, `/assets/site.css`, and `/assets/custom.css`: the site's own
//!   stylesheet as `set_own_css` parsed and wrote it (`crate::css`), linked after the brand's.
//!
//! Drafts and templates are never served. Text is escaped; Markdown goes through [`markdown`]; an
//! image, a button or a form frame is drawn only from an address [`image_ok`], [`safe_href`] or
//! [`form_ok`] takes. Each page served to a person (not a crawler) adds one to its day's count in
//! `website_view`. Signed in, whoever may read a page gets it as the site renders it, drafts
//! included, at `/api/app/website/preview/{id}` (the editor's preview).

use crate::pages::slugify;
use ferrum_domain::util::{b, id, rows, s};
use ferrum_kernel::brand::PublicBrand;
use ferrum_kernel::{Ctx, Doc, Error, Filter, Kernel, Result, Site, SiteRequest, SiteResponse, Tx};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use serde_json::{Value, json};
use uuid::Uuid;

const CSS: &str = include_str!("../assets/site.css");
/// Posts on the blog and the home page at most.
const POSTS: u32 = 50;
/// Entries of the menu at most (pages and links, with the pages under them).
const MENU: usize = 60;
/// The longest address looked up among the redirects.
pub(crate) const PATH_MAX: usize = 300;

pub struct WebsiteSite;

#[async_trait::async_trait]
impl Site for WebsiteSite {
    /// The site's pages at the root of its `site:website` host, so a domain can be given to it.
    fn serves_pages(&self) -> bool {
        true
    }

    async fn handle(&self, k: &Kernel, req: SiteRequest) -> Result<SiteResponse> {
        let path = req.path.trim_start_matches('/');
        if let Some(id) = path.strip_prefix("preview/") {
            return preview(k, &req, id).await;
        }
        let Some(rest) = path.strip_prefix("_site").filter(|r| r.is_empty() || r.starts_with('/')) else {
            return Err(Error::NotFound(format!("website endpoint {} {}", req.method, req.path)));
        };
        if req.method != "GET" {
            return Err(Error::NotFound("the site is read only".into()));
        }
        let origin = req.headers.get("x-ferrum-site-origin").and_then(Value::as_str).unwrap_or_default().trim_end_matches('/').to_string();
        let agent = req.headers.get("user-agent").and_then(Value::as_str).unwrap_or_default();
        let ctx = Ctx::system(req.tenant, k.registry.schema(req.tenant).await?);
        let mut tx = k.db.tenant_tx(req.tenant).await?;
        // The languages the visitor asked for (the platform's header, never the caller's) and an explicit `?lang=`.
        let asked: Vec<String> = req
            .headers
            .get("x-ferrum-languages")
            .and_then(Value::as_str)
            .map(|h| h.split(',').map(str::trim).filter(|c| ferrum_kernel::lang::valid_code(c)).map(str::to_lowercase).collect())
            .unwrap_or_default();
        let wants = req.query.get("lang").and_then(Value::as_str).map(str::to_lowercase).filter(|c| ferrum_kernel::lang::valid_code(c));
        let visitor = Visitor { asked, wants };
        let out = page(k, &ctx, &mut tx, rest.trim_matches('/'), &origin, !crawler(agent), &visitor).await;
        tx.commit().await?;
        out
    }
}

/// What a visitor asked for: the languages their browser prefers, in order, and a `?lang=` of the address.
struct Visitor {
    asked: Vec<String>,
    wants: Option<String>,
}

/// The site's fixed words in the languages it has them in (`assets/words`); a language it lacks reads English.
static WORDS: std::sync::LazyLock<std::collections::HashMap<&'static str, Value>> = std::sync::LazyLock::new(|| {
    [("en", include_str!("../assets/words/en.json")), ("ar", include_str!("../assets/words/ar.json")), ("hi", include_str!("../assets/words/hi.json"))]
        .into_iter()
        .map(|(l, j)| (l, serde_json::from_str(j).expect("a words file is JSON")))
        .collect()
});

fn word(lang: &str, key: &str) -> String {
    let base = lang.split('-').next().unwrap_or_default().to_ascii_lowercase();
    [base.as_str(), "en"].iter().find_map(|l| WORDS.get(l).and_then(|w| w.get(key)).and_then(Value::as_str)).unwrap_or_default().to_string()
}

/// The page to show for `chosen`: `p` when it is in that language, else its translation in it (a page of its group
/// that is published), else `p`. `all`: every published page that is not a template.
fn in_language<'a>(p: &'a Doc, all: &'a [Doc], chosen: &str) -> &'a Doc {
    let root = id(p, "translation_of").or_else(|| id(p, "id"));
    let same = |d: &Doc| s(d, "language").is_some_and(|l| l.eq_ignore_ascii_case(chosen));
    if same(p) {
        return p;
    }
    all.iter().find(|d| same(d) && root.is_some() && (id(d, "id") == root || id(d, "translation_of") == root)).unwrap_or(p)
}

/// A crawler or a link preview (`User-Agent` naming itself so): served, never counted.
pub(crate) fn crawler(agent: &str) -> bool {
    let a = agent.to_ascii_lowercase();
    ["bot", "crawl", "spider", "preview"].iter().any(|w| a.contains(w))
}

/// `GET preview/{id}`: a page or post, drafts included, as the site renders its text and blocks, for
/// whoever may read it with their own rights: `{title, html}`.
async fn preview(k: &Kernel, req: &SiteRequest, id: &str) -> Result<SiteResponse> {
    let user = req.user.as_ref().ok_or_else(|| Error::Unauthorized("sign in first".into()))?;
    if req.method != "GET" {
        return Err(Error::NotFound("the preview is read only".into()));
    }
    let id: Uuid = id.parse().map_err(|_| Error::NotFound("page".into()))?;
    let page = k.get(user, "WebPage", id, false).await?;
    // What the blocks show besides the page (the latest posts, the workspace's address name) is the site's, public.
    let ctx = Ctx::system(user.tenant, user.schema.clone());
    let mut tx = k.db.tenant_tx(user.tenant).await?;
    let ws = workspace(&mut tx, user.tenant).await?;
    // In the editor the form's page is on the editor's own address.
    let frames = ctx.schema.entity("Form").map(|_| Frames { base: String::new(), lang: None });
    let lang = s(&page, "language").filter(|l| ferrum_kernel::tenant::valid_language(l)).unwrap_or(&ws.language).to_string();
    let body = format!("{}{}", markdown(s(&page, "body").unwrap_or_default()), blocks(k, &ctx, &mut tx, &ws, &page, frames, &lang).await?);
    tx.commit().await?;
    let mut r = SiteResponse::json(200, &json!({"title": s(&page, "title"), "html": body}));
    r.headers.push(("cache-control".into(), "no-store".into()));
    Ok(r)
}

/// The workspace a site is of: its address name, its name and its language.
pub(crate) struct Workspace {
    pub slug: String,
    pub name: String,
    pub language: String,
}

pub(crate) async fn workspace(tx: &mut Tx, tenant: Uuid) -> Result<Workspace> {
    let (slug, name, language): (String, String, Option<String>) =
        sqlx::query_as("select slug, name, settings->>'language' from tenant where id = $1").bind(tenant).fetch_one(&mut **tx).await?;
    let language = language.filter(|l| ferrum_kernel::tenant::valid_language(l)).unwrap_or_else(|| "en".into());
    Ok(Workspace { slug, name, language })
}

/// One entry of the menu: where it goes, its words, and the pages under it.
struct Item {
    href: String,
    label: String,
    under: Vec<(String, String)>,
}

/// The site's name, words, menu and look, from its settings, its published pages and its brand.
struct Info {
    ws: Workspace,
    title: String,
    tagline: String,
    blog: String,
    footer: String,
    menu: Vec<Item>,
    layout: String,
    /// The language of the site's fixed words for this visitor.
    chosen: String,
    brand: Option<PublicBrand>,
    /// The version of the site's own stylesheet when it has one (the settings record's).
    own_css: Option<i64>,
}

/// The settings record with its tables (`find_tx` leaves tables out).
async fn settings(k: &Kernel, ctx: &Ctx, tx: &mut Tx) -> Result<Doc> {
    match k.find_tx(ctx, tx, "WebsiteSettings", &[], None, 1).await?.into_iter().next().and_then(|d| id(&d, "id")) {
        Some(sid) => k.get_tx(ctx, tx, "WebsiteSettings", sid, false).await,
        None => Ok(Doc::new()),
    }
}

/// `chosen`: the language the site speaks to this visitor (menu entries show their translation in it, `all` being the
/// published pages to find it among, and the fixed words follow it).
async fn info(k: &Kernel, ctx: &Ctx, tx: &mut Tx, origin: &str, ws: Workspace, chosen: &str, all: &[Doc]) -> Result<Info> {
    let settings = settings(k, ctx, tx).await?;
    let text = |f: &str, default: &str| s(&settings, f).filter(|t| !t.trim().is_empty()).unwrap_or(default).to_string();
    let pages: Vec<Doc> = k
        .find_tx(ctx, tx, "WebPage", &[Filter::eq("status", "Published"), Filter::eq("in_menu", true)], Some("menu_order asc"), 200)
        .await?
        .into_iter()
        // A translation is reached through the page it translates; a template is never served.
        .filter(|p| !b(p, "is_template") && id(p, "translation_of").is_none())
        .collect();
    let order = |p: &Doc| (p.get("menu_order").and_then(Value::as_i64).unwrap_or(100), s(p, "title").unwrap_or_default().to_lowercase());
    let mut top: Vec<(i64, String, Item, Option<Uuid>)> = Vec::new();
    for p in pages.iter().filter(|p| id(p, "menu_parent").is_none()) {
        let (n, key) = order(p);
        let shown = in_language(p, all, chosen);
        let (Some(slug), Some(title)) = (s(shown, "slug"), s(shown, "title")) else { continue };
        top.push((n, key, Item { href: format!("/{slug}"), label: title.to_string(), under: vec![] }, id(p, "id")));
    }
    for link in rows(&settings, "menu_links") {
        let (Some(url), Some(label)) = (s(&link, "url"), s(&link, "label")) else { continue };
        if safe_href(url) {
            let n = link.get("menu_order").and_then(Value::as_i64).unwrap_or(100);
            top.push((n, label.to_lowercase(), Item { href: url.to_string(), label: label.to_string(), under: vec![] }, None));
        }
    }
    let mut under: Vec<&Doc> = pages.iter().filter(|p| id(p, "menu_parent").is_some()).collect();
    under.sort_by_key(|p| order(p));
    for p in under {
        // Only under a page the menu shows: a page under one taken back is not shown.
        let parent = id(p, "menu_parent");
        let shown = in_language(p, all, chosen);
        if let (Some(t), Some(slug), Some(title)) = (top.iter_mut().find(|t| t.3.is_some() && t.3 == parent), s(shown, "slug"), s(shown, "title")) {
            t.2.under.push((format!("/{slug}"), title.to_string()));
        }
    }
    top.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let mut room = MENU;
    let menu = top
        .into_iter()
        .map_while(|(_, _, mut item, _)| {
            room = room.checked_sub(1)?;
            item.under.truncate(room);
            room -= item.under.len();
            Some(item)
        })
        .collect();
    // The brand the settings name, else the address's, else the workspace's default.
    let host = origin.split_once("://").map(|(_, h)| h).filter(|h| !h.is_empty());
    let host_brand = match host {
        Some(h) => k.host_brand(h).await?,
        None => None,
    };
    let brand = k.public_brand(ctx.tenant, id(&settings, "brand"), host_brand).await?;
    Ok(Info {
        title: s(&settings, "site_title").map(str::trim).filter(|t| !t.is_empty()).unwrap_or(&ws.name).to_string(),
        tagline: text("tagline", ""),
        blog: text("blog_title", &word(chosen, "blog")),
        chosen: chosen.to_string(),
        footer: text("footer", ""),
        menu,
        layout: match s(&settings, "layout") {
            Some("Centred") => "centred",
            Some("Wide") => "wide",
            _ => "classic",
        }
        .into(),
        brand,
        own_css: s(&settings, "custom_css").filter(|c| !c.is_empty()).and(settings.get("version").and_then(Value::as_i64).or(Some(0))),
        ws,
    })
}

/// A published page that is not a template, with its blocks.
async fn published(k: &Kernel, ctx: &Ctx, tx: &mut Tx, filter: Filter) -> Result<Option<Doc>> {
    let hit = k.find_tx(ctx, tx, "WebPage", &[filter, Filter::eq("status", "Published")], None, 1).await?.into_iter().next();
    match hit.filter(|p| !b(p, "is_template")).and_then(|p| id(&p, "id")) {
        Some(pid) => Ok(Some(k.get_tx(ctx, tx, "WebPage", pid, false).await?)),
        None => Ok(None),
    }
}

async fn page(k: &Kernel, ctx: &Ctx, tx: &mut Tx, path: &str, origin: &str, count: bool, visitor: &Visitor) -> Result<SiteResponse> {
    match path {
        "assets/site.css" => {
            let mut r = SiteResponse::text(200, "text/css; charset=utf-8", CSS);
            r.headers.push(("cache-control".into(), "public, max-age=31536000, immutable".into()));
            return Ok(r);
        }
        "assets/custom.css" => {
            // Only ever the sheet as parsed and written again; the site's policy (style-src 'self') stays on it.
            let sheet = k.find_tx(ctx, tx, "WebsiteSettings", &[], None, 1).await?.into_iter().next().and_then(|d| s(&d, "custom_css").map(str::to_string));
            let sheet = sheet.filter(|c| !c.is_empty()).ok_or_else(|| Error::NotFound("stylesheet".into()))?;
            let mut r = SiteResponse::text(200, "text/css; charset=utf-8", sheet);
            r.headers.push(("cache-control".into(), "public, max-age=31536000, immutable".into()));
            r.headers.push(("x-content-type-options".into(), "nosniff".into()));
            return Ok(r);
        }
        "robots.txt" => return Ok(SiteResponse::text(200, "text/plain; charset=utf-8", format!("User-agent: *\nAllow: /\nSitemap: {origin}/sitemap.xml\n"))),
        "sitemap.xml" => {
            let pages = k.find_tx(ctx, tx, "WebPage", &[Filter::eq("status", "Published")], Some("published_at desc"), 5000).await?;
            let mut xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"><url><loc>{0}/</loc></url><url><loc>{0}/blog</loc></url>"#,
                esc(origin)
            );
            // Hidden from search engines and templates are not listed.
            for p in pages.iter().filter(|p| !b(p, "noindex") && !b(p, "is_template")) {
                let day = s(p, "published_at").map(|t| t.chars().take(10).collect::<String>()).unwrap_or_default();
                xml.push_str(&format!("<url><loc>{}/{}</loc><lastmod>{}</lastmod></url>", esc(origin), esc(s(p, "slug").unwrap_or_default()), esc(&day)));
            }
            xml.push_str("</urlset>");
            return Ok(SiteResponse::text(200, "application/xml; charset=utf-8", xml));
        }
        _ => {}
    }
    let ws = workspace(tx, ctx.tenant).await?;
    // Every published page that is not a template: where translations are found and which languages the site offers.
    let mut all = k.find_tx(ctx, tx, "WebPage", &[Filter::eq("status", "Published")], None, 1000).await?;
    all.retain(|p| !b(p, "is_template"));
    let mut offered = vec![ws.language.clone()];
    for l in all.iter().filter_map(|p| s(p, "language").filter(|l| ferrum_kernel::tenant::valid_language(l))) {
        if !offered.iter().any(|o| o.eq_ignore_ascii_case(l)) {
            offered.push(l.to_string());
        }
    }
    let visit_lang = ferrum_kernel::lang::choose(&offered, &visitor.asked);
    let doc = match path {
        "" => match k.find_tx(ctx, tx, "WebsiteSettings", &[], None, 1).await?.into_iter().next().and_then(|d| id(&d, "home_page")) {
            Some(home) => match published(k, ctx, tx, Filter::eq("id", home.to_string())).await? {
                // The home page in the visitor's language when it has been translated into it.
                Some(h) => match id(in_language(&h, &all, &visit_lang), "id").filter(|t| Some(*t) != id(&h, "id")) {
                    Some(t) => published(k, ctx, tx, Filter::eq("id", t.to_string())).await?.or(Some(h)),
                    None => Some(h),
                },
                None => None,
            },
            None => None,
        },
        "blog" => None,
        slug if slugify(slug) == slug => match published(k, ctx, tx, Filter::eq("slug", slug)).await? {
            Some(p) => Some(p),
            None => return redirect(k, ctx, tx, path).await,
        },
        _ => return redirect(k, ctx, tx, path).await,
    };
    // `?lang=` on a page that has been translated into it: that translation, else the page as it is.
    if let (Some(p), Some(want)) = (&doc, &visitor.wants) {
        let to = in_language(p, &all, want);
        if id(to, "id") != id(p, "id")
            && let Some(slug) = s(to, "slug").filter(|sl| slugify(sl) == *sl)
        {
            let mut r = SiteResponse::text(302, "text/plain; charset=utf-8", "");
            r.headers.push(("location".into(), format!("/{slug}")));
            r.headers.push(("cache-control".into(), "no-store".into()));
            return Ok(r);
        }
    }
    // The language of the page's own words, else the visitor's.
    let chosen = doc.as_ref().and_then(|p| s(p, "language").filter(|l| ferrum_kernel::tenant::valid_language(l))).map(str::to_string).unwrap_or(visit_lang);
    let site = info(k, ctx, tx, origin, ws, &chosen, &all).await?;
    let scheme = if origin.starts_with("http://") { "http" } else { "https" };
    let served = match &doc {
        Some(p) => format!("/{}", s(p, "slug").unwrap_or_default()),
        None if path == "blog" => "/blog".into(),
        None => "/".into(),
    };
    let html = match doc {
        Some(p) => {
            let title = s(&p, "title").unwrap_or_default();
            let when = (s(&p, "kind") == Some("Post"))
                .then(|| {
                    s(&p, "published_at")
                        .map(|t| format!(r#"<p class="when"><time datetime="{0}">{0}</time></p>"#, esc(&t.chars().take(10).collect::<String>())))
                })
                .flatten()
                .unwrap_or_default();
            let frames = form_base(k, ctx, scheme).await?.map(|base| Frames { base, lang: Some(chosen.clone()) });
            let drawn = blocks(k, ctx, tx, &site.ws, &p, frames, &chosen).await?;
            let main = format!("<article><h1>{}</h1>{when}{}{drawn}</article>", esc(title), markdown(s(&p, "body").unwrap_or_default()));
            let meta = meta_of(k, ctx, tx, &site, origin, &served, &p).await?;
            // The platform's helper that sizes the frames: only where a frame is drawn, from the site's own address.
            layout(&site, origin, &meta, &main, drawn.contains(r#"<iframe class="form-frame""#))
        }
        None => {
            let posts = latest(k, ctx, tx, POSTS).await?;
            let (heading, description) = if path == "blog" { (site.blog.clone(), site.tagline.clone()) } else { (site.title.clone(), site.tagline.clone()) };
            let meta = Meta { path: served.clone(), title: heading.clone(), description, lang: chosen.clone(), ..Meta::default() };
            layout(&site, origin, &meta, &format!("<h1>{}</h1>{}", esc(&heading), post_list(&posts, &chosen)), false)
        }
    };
    if count {
        // One more view of this address today (the workspace's day). Only addresses that answer a page are counted, so
        // the rows stay at most one per page and day however many requests come.
        sqlx::query(
            "insert into website_view (tenant_id, path, day, views) values ($1, $2, (now() at time zone $3)::date, 1) \
             on conflict (tenant_id, path, day) do update set views = website_view.views + 1",
        )
        .bind(ctx.tenant)
        .bind(&served)
        .bind(&ctx.schema.timezone)
        .execute(&mut **tx)
        .await?;
    }
    let mut r = SiteResponse::text(200, "text/html; charset=utf-8", html);
    // The menu and the home page follow the visitor's languages.
    r.headers.push(("vary".into(), "accept-language".into()));
    Ok(r)
}

/// An address no page has: the redirect from it (permanent 301 or for now 302), once, never followed further here;
/// else not found.
async fn redirect(k: &Kernel, ctx: &Ctx, tx: &mut Tx, path: &str) -> Result<SiteResponse> {
    let not_found = || Error::NotFound("page".into());
    if path.is_empty() || path.len() > PATH_MAX {
        return Err(not_found());
    }
    let from = format!("/{path}");
    let hit = k.find_tx(ctx, tx, "WebRedirect", &[Filter::eq("from_path", from.as_str())], None, 1).await?.into_iter().next().ok_or_else(not_found)?;
    let to = s(&hit, "to").filter(|t| crate::redirects::target_ok(t)).ok_or_else(not_found)?;
    let permanent = b(&hit, "permanent");
    let mut r = SiteResponse::text(if permanent { 301 } else { 302 }, "text/plain; charset=utf-8", "");
    r.headers.push(("location".into(), to.to_string()));
    r.headers.push(("cache-control".into(), if permanent { "public, max-age=3600" } else { "no-store" }.into()));
    Ok(r)
}

/// The newest published posts that are not templates.
async fn latest(k: &Kernel, ctx: &Ctx, tx: &mut Tx, n: u32) -> Result<Vec<Doc>> {
    let mut posts = k.find_tx(ctx, tx, "WebPage", &[Filter::eq("status", "Published"), Filter::eq("kind", "Post")], Some("published_at desc"), n + 5).await?;
    posts.retain(|p| !b(p, "is_template"));
    posts.truncate(n as usize);
    Ok(posts)
}

fn post_list(posts: &[Doc], lang: &str) -> String {
    let items: String = posts
        .iter()
        .map(|p| {
            let day = s(p, "published_at").map(|t| t.chars().take(10).collect::<String>()).unwrap_or_default();
            let summary = s(p, "summary").map(|t| format!("<p>{}</p>", esc(t))).unwrap_or_default();
            format!(
                r#"<li><a href="/{}">{}</a> <time datetime="{2}">{2}</time>{summary}</li>"#,
                esc(s(p, "slug").unwrap_or_default()),
                esc(s(p, "title").unwrap_or_default()),
                esc(&day)
            )
        })
        .collect();
    if items.is_empty() { format!(r#"<p class="muted">{}</p>"#, esc(&word(lang, "nothing"))) } else { format!(r#"<ul class="posts">{items}</ul>"#) }
}

/// Where a Form block's frame takes the form from: the workspace's portal address, else its main staff address; both
/// carry the public pages and let the workspace's own addresses frame them (BD-80). `None`: Forms is not installed, or
/// the workspace has no such address.
async fn form_base(k: &Kernel, ctx: &Ctx, scheme: &str) -> Result<Option<String>> {
    if ctx.schema.entity("Form").is_none() {
        return Ok(None);
    }
    for target in ["portal", "shell"] {
        if let Some(h) = k.serving_hosts(ctx.tenant, target).await?.into_iter().next() {
            return Ok(Some(format!("{scheme}://{h}")));
        }
    }
    Ok(None)
}

/// Where a Form block's frame points: the address its pages are on (empty: the same address, the editor's preview)
/// and the language it is asked to speak.
pub(crate) struct Frames {
    pub base: String,
    pub lang: Option<String>,
}

/// A page's blocks, in order. `frames`: where a Form block's frame points (`None`: Form blocks draw nothing); `lang`:
/// the language of the fixed words in them.
pub(crate) async fn blocks(k: &Kernel, ctx: &Ctx, tx: &mut Tx, ws: &Workspace, page: &Doc, frames: Option<Frames>, lang: &str) -> Result<String> {
    let mut out = String::new();
    for bl in rows(page, "blocks") {
        let heading = s(&bl, "heading").map(str::trim).filter(|h| !h.is_empty());
        let h2 = heading.map(|h| format!("<h2>{}</h2>", esc(h))).unwrap_or_default();
        let text = s(&bl, "text").map(markdown).unwrap_or_default();
        let image = || {
            s(&bl, "image")
                .filter(|u| image_ok(u, &ws.slug))
                .map(|u| format!(r#"<img src="{}" alt="{}" loading="lazy">"#, esc(u), esc(s(&bl, "image_alt").unwrap_or_default())))
        };
        let button = || match (s(&bl, "button_label").map(str::trim).filter(|l| !l.is_empty()), s(&bl, "button_url").filter(|u| safe_href(u))) {
            (Some(label), Some(url)) => format!(r#"<p><a class="button" href="{}">{}</a></p>"#, esc(url), esc(label)),
            _ => String::new(),
        };
        let block = match s(&bl, "kind").unwrap_or_default() {
            "Text" => format!(r#"<section class="block block-text">{h2}{text}</section>"#),
            "Image" => match image() {
                Some(img) => {
                    let caption = heading.map(|h| format!("<figcaption>{}</figcaption>", esc(h))).unwrap_or_default();
                    format!(r#"<figure class="block block-image">{img}{caption}</figure>"#)
                }
                None => String::new(),
            },
            "Hero" => format!(r#"<section class="block block-hero">{h2}{text}{}{}</section>"#, image().unwrap_or_default(), button()),
            "Call to Action" => format!(r#"<section class="block block-cta">{h2}{text}{}</section>"#, button()),
            "Form" => match (&frames, s(&bl, "form").filter(|f| form_ok(f))) {
                (Some(Frames { base, lang }), Some(form)) => format!(
                    r#"<section class="block block-form">{h2}<iframe class="form-frame" src="{}" title="{}" loading="lazy" data-ferrum-embed></iframe></section>"#,
                    esc(&format!("{base}/forms/f/{}/{form}?embed=1{}", ws.slug, lang.as_deref().map(|l| format!("&lang={l}")).unwrap_or_default())),
                    esc(heading.unwrap_or(form))
                ),
                _ => String::new(),
            },
            "Latest Posts" => {
                let n = bl.get("posts").and_then(Value::as_u64).unwrap_or(5).clamp(1, 20) as u32;
                format!(r#"<section class="block block-posts">{h2}{}</section>"#, post_list(&latest(k, ctx, tx, n).await?, lang))
            }
            _ => String::new(),
        };
        out.push_str(&block);
    }
    Ok(out)
}

/// What a page's `<head>` says about it.
#[derive(Default)]
struct Meta {
    path: String,
    title: String,
    seo_title: Option<String>,
    description: String,
    lang: String,
    noindex: bool,
    canonical: Option<String>,
    image: Option<String>,
    /// Its translations' (and its own) language and address, when it has any.
    alternates: Vec<(String, String)>,
}

async fn meta_of(k: &Kernel, ctx: &Ctx, tx: &mut Tx, site: &Info, origin: &str, path: &str, p: &Doc) -> Result<Meta> {
    let lang = s(p, "language").filter(|l| ferrum_kernel::tenant::valid_language(l)).unwrap_or(&site.ws.language).to_string();
    // The page and its translations: the page it translates and every translation of that one.
    let mut alternates = Vec::new();
    if let Some(root) = id(p, "translation_of").or_else(|| id(p, "id")) {
        let mut group = k.find_tx(ctx, tx, "WebPage", &[Filter::eq("translation_of", root.to_string()), Filter::eq("status", "Published")], None, 50).await?;
        if !group.is_empty() {
            group.extend(k.find_tx(ctx, tx, "WebPage", &[Filter::eq("id", root.to_string()), Filter::eq("status", "Published")], None, 1).await?);
            for m in group.iter().filter(|m| !b(m, "noindex") && !b(m, "is_template")) {
                if let (Some(l), Some(slug)) = (s(m, "language").filter(|l| ferrum_kernel::tenant::valid_language(l)), s(m, "slug")) {
                    alternates.push((l.to_string(), format!("{origin}/{slug}")));
                }
            }
            alternates.sort();
        }
    }
    let image = s(p, "og_image").filter(|u| image_ok(u, &site.ws.slug)).map(|u| if u.starts_with('/') { format!("{origin}{u}") } else { u.to_string() });
    Ok(Meta {
        path: path.to_string(),
        title: s(p, "title").unwrap_or_default().to_string(),
        seo_title: s(p, "seo_title").map(str::trim).filter(|t| !t.is_empty()).map(str::to_string),
        description: s(p, "summary").unwrap_or_default().to_string(),
        lang,
        noindex: b(p, "noindex"),
        canonical: s(p, "canonical_url").filter(|u| u.starts_with("https://") && safe_href(u)).map(str::to_string),
        image,
        alternates,
    })
}

fn layout(site: &Info, origin: &str, m: &Meta, main: &str, embed: bool) -> String {
    let shown = m.seo_title.as_deref().unwrap_or(&m.title);
    let full = if shown.is_empty() || shown == site.title { esc(&site.title) } else { format!("{} · {}", esc(shown), esc(&site.title)) };
    // What link previews read: the page's title and summary, the site's name, and its address.
    let mut og = format!(
        r#"<meta property="og:type" content="website"><meta property="og:site_name" content="{}"><meta property="og:title" content="{}">"#,
        esc(&site.title),
        esc(if m.title.is_empty() { &site.title } else { &m.title })
    );
    if !m.description.is_empty() {
        og.push_str(&format!(r#"<meta property="og:description" content="{}">"#, esc(&m.description)));
    }
    if !origin.is_empty() {
        og.push_str(&format!(r#"<meta property="og:url" content="{}{}">"#, esc(origin), esc(&m.path)));
    }
    if let Some(img) = &m.image {
        og.push_str(&format!(r#"<meta property="og:image" content="{}"><meta name="twitter:card" content="summary_large_image">"#, esc(img)));
    }
    let description = if m.description.is_empty() { String::new() } else { format!(r#"<meta name="description" content="{}">"#, esc(&m.description)) };
    let robots = if m.noindex { r#"<meta name="robots" content="noindex">"# } else { "" };
    let canonical = match (&m.canonical, origin.is_empty()) {
        (Some(c), _) => format!(r#"<link rel="canonical" href="{}">"#, esc(c)),
        (None, false) => format!(r#"<link rel="canonical" href="{}{}">"#, esc(origin), esc(&m.path)),
        (None, true) => String::new(),
    };
    let hreflang: String = m.alternates.iter().map(|(l, href)| format!(r#"<link rel="alternate" hreflang="{}" href="{}">"#, esc(l), esc(href))).collect();
    let menu: String = site
        .menu
        .iter()
        .map(|i| {
            let link = format!(r#"<a href="{}">{}</a>"#, esc(&i.href), esc(&i.label));
            if i.under.is_empty() {
                return format!("<li>{link}</li>");
            }
            let under: String = i.under.iter().map(|(href, t)| format!(r#"<li><a href="{}">{}</a></li>"#, esc(href), esc(t))).collect();
            format!("<li><details><summary>{}</summary><ul><li>{link}</li>{under}</ul></details></li>", esc(&i.label))
        })
        .collect();
    let tagline = if site.tagline.is_empty() { String::new() } else { format!(r#"<p class="tagline">{}</p>"#, esc(&site.tagline)) };
    let ws = &site.ws.slug;
    let brand_head = site.brand.as_ref().map(|b| b.head(ws)).unwrap_or_default();
    let own = site.own_css.map(|v| format!(r#"<link rel="stylesheet" href="/assets/custom.css?v={v}">"#)).unwrap_or_default();
    let logo = site.brand.as_ref().and_then(|b| b.file_href(ws, "logo").map(|l| (l, b.file_href(ws, "logo_dark"))));
    let mark = match logo {
        Some((light, dark)) => {
            let dark = dark.map(|d| format!(r#"<source media="(prefers-color-scheme: dark)" srcset="{}">"#, esc(&d))).unwrap_or_default();
            format!(r#"<picture>{dark}<img src="{}" alt="{}"></picture>"#, esc(&light), esc(&site.title))
        }
        None => esc(&site.title),
    };
    let footer_text = match (site.footer.is_empty(), site.brand.as_ref().map(|b| b.footer_text.as_str()).filter(|t| !t.is_empty())) {
        (false, _) => esc(&site.footer),
        (true, Some(t)) => esc(t),
        (true, None) => format!("© {}", esc(&site.title)),
    };
    let links: String =
        site.brand.iter().flat_map(|b| b.links.iter()).map(|(label, url)| format!(r#"<li><a href="{}">{}</a></li>"#, esc(url), esc(label))).collect();
    let links = if links.is_empty() { links } else { format!(r#"<ul class="links">{links}</ul>"#) };
    let dir = if ferrum_kernel::layout::rtl(&m.lang) { "rtl" } else { "ltr" };
    format!(
        r##"<!doctype html><html lang="{lang}" dir="{dir}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{full}</title>{description}{robots}{canonical}{hreflang}{og}<link rel="stylesheet" href="/assets/site.css?v={v}">{brand_head}{own}</head><body class="layout-{layout}"><a class="skip" href="#main">{skip}</a><header class="top"><a class="brand" href="/">{mark}</a>{tagline}<nav aria-label="Site"><ul>{menu}<li><a href="/blog">{blog}</a></li></ul></nav></header><main id="main">{main}</main><footer>{footer_text}{links}</footer>{script}</body></html>"##,
        lang = esc(&m.lang),
        v = CSS.len(),
        layout = site.layout,
        blog = esc(&site.blog),
        skip = esc(&word(&site.chosen, "skip")),
        script = if embed { r#"<script src="/_shell/v1/embed.js" async></script>"# } else { "" },
    )
}

/// Text for HTML, attributes included.
pub(crate) fn esc(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// Where a link may go: the web, mail, or this site's own paths (not another site's by `//` or `/\`).
pub(crate) fn safe_href(url: &str) -> bool {
    let plain = !url.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\');
    plain
        && (url.starts_with("https://")
            || url.starts_with("http://")
            || url.starts_with("mailto:")
            || url.starts_with('#')
            || (url.starts_with('/') && !url.starts_with("//")))
}

/// A picture a page may show: a public file of the platform (`/files/public/{id}`), this workspace's DAM web address
/// (`/api/site/{workspace}/dam/w/{id}`), or an `https://` address.
pub(crate) fn image_ok(url: &str, workspace: &str) -> bool {
    let uuid_after = |prefix: &str| url.strip_prefix(prefix).is_some_and(|rest| rest.parse::<Uuid>().is_ok());
    uuid_after("/files/public/") || uuid_after(&format!("/api/site/{workspace}/dam/w/")) || (url.starts_with("https://") && safe_href(url))
}

/// A Forms form's address name as a frame may name it.
pub(crate) fn form_ok(slug: &str) -> bool {
    (1..=80).contains(&slug.len()) && slug.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// A page's Markdown as HTML: tables and strikethrough; raw HTML never passes (its text is
/// dropped), a link that goes elsewhere than [`safe_href`] keeps only its text, and an image is
/// shown only from an `https://` address (otherwise its description stays as text).
pub(crate) fn markdown(source: &str) -> String {
    // For each open link and image: whether its start was kept.
    let mut open: Vec<bool> = Vec::new();
    let events = Parser::new_ext(source, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH).filter_map(|e| match e {
        Event::Html(_) | Event::InlineHtml(_) | Event::Start(Tag::HtmlBlock) | Event::End(TagEnd::HtmlBlock) => None,
        Event::Start(Tag::Link { link_type, dest_url, title, id }) => {
            let ok = safe_href(&dest_url);
            open.push(ok);
            ok.then_some(Event::Start(Tag::Link { link_type, dest_url, title, id }))
        }
        Event::Start(Tag::Image { link_type, dest_url, title, id }) => {
            let ok = dest_url.starts_with("https://") && safe_href(&dest_url);
            open.push(ok);
            ok.then_some(Event::Start(Tag::Image { link_type, dest_url, title, id }))
        }
        Event::End(TagEnd::Link) | Event::End(TagEnd::Image) => open.pop().unwrap_or(false).then_some(e),
        other => Some(other),
    });
    let mut out = String::with_capacity(source.len() + source.len() / 4);
    pulldown_cmark::html::push_html(&mut out, events);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_ok_takes_three_shapes() {
        let id = "0190f3a0-0000-7000-8000-000000000001";
        assert!(image_ok(&format!("/files/public/{id}"), "acme"));
        assert!(image_ok(&format!("/api/site/acme/dam/w/{id}"), "acme"));
        assert!(image_ok("https://cdn.acme.test/a.png", "acme"));
        for bad in [
            format!("/api/site/other/dam/w/{id}"),
            "/files/public/not-an-id".into(),
            format!("/files/{id}"),
            "//evil.test/a.png".into(),
            "http://acme.test/a.png".into(),
            "data:image/png;base64,AA".into(),
            "https://x.test/a b.png".into(),
            format!("/files/public/{id}/../x"),
        ] {
            assert!(!image_ok(&bad, "acme"), "{bad}");
        }
    }

    #[test]
    fn links_never_leave_by_a_backslash() {
        assert!(!safe_href("/\\evil.test") && !safe_href("//evil.test") && !safe_href("javascript:alert(1)"));
        assert!(safe_href("/about") && safe_href("https://acme.test") && safe_href("mailto:a@acme.test"));
    }

    #[test]
    fn form_addresses_are_plain() {
        assert!(form_ok("contact-us") && form_ok("a1"));
        assert!(!form_ok("") && !form_ok("Contact") && !form_ok("a/b") && !form_ok("a?x=1") && !form_ok(&"a".repeat(81)) && !form_ok("a\"b"));
    }

    #[test]
    fn crawlers_are_told_apart() {
        assert!(crawler("Mozilla/5.0 (compatible; Googlebot/2.1)") && crawler("facebookexternalhit Preview") && crawler("SomeSpider"));
        assert!(!crawler("Mozilla/5.0 (Macintosh) Safari/605.1.15") && !crawler(""));
    }
}
