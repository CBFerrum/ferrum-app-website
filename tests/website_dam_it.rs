//! Website with Digital Assets (`FERRUM_WEBSITE_DAM_TEST_DATABASE_URL`, default
//! `postgres://ferrum:ferrum@localhost:5432/ferrum_website_dam_test`; reset first): `place_asset` through the platform's
//! gate against a stand-in of DAM that has the contract of `dam.media_asset.publish_web` (an approved asset gives a
//! web address for a placement, the same address again for the same placement, and is refused otherwise). The real DAM
//! needs Drive and its files; what Website relies on is the operation's name, its parameters and its answer.

use async_trait::async_trait;
use ferrum_domain::util::{id, sys};
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, DocHook, Error, Filter, HookCtx, HookRegistry, Kernel, KernelSettings, Result};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

const DAM_PACKAGE: &str = "package: dam\nversion: 0.1.10\nlabel: Digital Assets\ndepends: [core]\nmodules:\n  - {name: dam, label: Digital Assets, items: [MediaAsset, AssetUsage]}\nroles:\n  - name: Media User\n    description: Reads and uses assets\n    permissions:\n      - {entity: MediaAsset, read: true, write: true}\n      - {entity: AssetUsage, read: true}\n";
const DAM_ENTITIES: &str = r#"- name: MediaAsset
  label: Media Asset
  kind: master
  module: dam
  title_field: title
  fields:
    - {name: title, type: data, required: true}
    - {name: status, type: select, options: [Draft, Approved], default: Draft}
  actions:
    - name: publish_web
      label: Use on the Web
      permission: write
      condition: "doc.status == 'Approved'"
      params:
        - {name: placement, type: data, label: Where, required: true}
      contract:
        effect: transactional_action
        completion: "A Web usage of this asset exists for the placement and its address serves the approved version"
        returns: {type: object, properties: {url: {type: string}, usage: {type: string}}}
- name: AssetUsage
  label: Asset Usage
  kind: master
  module: dam
  title_field: placement
  fields:
    - {name: asset, type: link, to: MediaAsset, required: true}
    - {name: placement, type: data}
    - {name: url, type: data}
"#;

/// What DAM does for `publish_web`, as its contract says: one usage per asset and placement, its address by the usage.
struct StandIn;

#[async_trait]
impl DocHook for StandIn {
    fn name(&self) -> &'static str {
        "dam.stand_in"
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        if name != "publish_web" {
            return Ok(None);
        }
        let asset = id(doc, "id").unwrap();
        let placement = params["placement"].as_str().unwrap().to_string();
        let slug: String = sqlx::query_scalar("select slug from tenant where id = $1").bind(hc.ctx.tenant).fetch_one(&mut **hc.tx).await?;
        let system = sys(hc.ctx);
        let found = hc
            .kernel
            .find_tx(&system, hc.tx, "AssetUsage", &[Filter::eq("asset", asset.to_string()), Filter::eq("placement", placement.as_str())], None, 1)
            .await?;
        let usage = match found.first().and_then(|u| id(u, "id")) {
            Some(u) => u,
            None => {
                let made = hc.kernel.insert_tx(&system, hc.tx, "AssetUsage", obj(json!({"asset": asset.to_string(), "placement": placement}))).await?;
                id(&made, "id").unwrap()
            }
        };
        Ok(Some(json!({"url": format!("/api/site/{slug}/dam/w/{usage}"), "usage": usage.to_string()})))
    }
}

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn opener(url: &str) -> ferrum_kernel::vault::Opener {
    ferrum_kernel::vault::Opener {
        database_url: url.to_string(),
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    }
}

struct World {
    k: Arc<Kernel>,
}

struct Ws {
    tenant: Uuid,
    admin: Ctx,
    /// A Site Editor who is also a Media User.
    editor: Ctx,
    /// A Site Editor who may not read assets.
    plain: Ctx,
}

impl World {
    async fn workspace(&self, slug: &str, packages: &[&str]) -> Ws {
        let k = &self.k;
        let tenant = k
            .create_tenant(NewTenant {
                slug: slug.into(),
                name: format!("Acme {slug}"),
                admin_email: format!("admin@{slug}.test"),
                admin_password: "Correct-Horse-9".into(),
                admin_name: None,
                packages: packages.iter().map(|p| p.to_string()).collect(),
                settings: Some(json!({"timezone": "UTC"})),
            })
            .await
            .expect("tenant");
        let s = k.login(slug, &format!("admin@{slug}.test"), "Correct-Horse-9").await.expect("login");
        let admin = k.load_ctx(tenant, s.user, Some(s.token_version), "it".into()).await.expect("ctx");
        let user = |email: String, roles: Vec<String>| {
            let (k, admin) = (k.clone(), admin.clone());
            async move {
                let id = k.create_user(&admin, &email, &email, Some("Correct-Horse-9"), &roles, false).await.expect("user");
                let s = k.login(slug, &email, "Correct-Horse-9").await.expect("login");
                k.load_ctx(tenant, id, Some(s.token_version), "it".into()).await.expect("ctx")
            }
        };
        let mut roles = vec!["Site Editor".to_string()];
        if packages.contains(&"dam") {
            roles.push("Media User".into());
        }
        let editor = user(format!("ed@{slug}.test"), roles).await;
        let plain = user(format!("plain@{slug}.test"), vec!["Site Editor".into()]).await;
        Ws { tenant, admin, editor, plain }
    }

    async fn asset(&self, ws: &Ws, title: &str, status: &str) -> Uuid {
        let d = self.k.insert(&ws.admin, "MediaAsset", obj(json!({"title": title, "status": status}))).await.expect("asset");
        id(&d, "id").unwrap()
    }

    async fn page(&self, ws: &Ws, title: &str) -> Uuid {
        id(&self.k.insert(&ws.editor, "WebPage", obj(json!({"title": title}))).await.expect("page"), "id").unwrap()
    }

    async fn blocks(&self, ws: &Ws, page: Uuid) -> Vec<Value> {
        let mut tx = self.k.db.tenant_tx(ws.tenant).await.unwrap();
        let d = self.k.get_tx(&ws.admin, &mut tx, "WebPage", page, false).await.unwrap();
        tx.commit().await.unwrap();
        d.get("blocks").and_then(Value::as_array).cloned().unwrap_or_default()
    }

    async fn usages(&self, ws: &Ws) -> usize {
        let mut tx = self.k.db.tenant_tx(ws.tenant).await.unwrap();
        let n = self.k.find_tx(&ws.admin, &mut tx, "AssetUsage", &[], None, 100).await.unwrap().len();
        tx.commit().await.unwrap();
        n
    }

    async fn place(&self, who: &Ctx, page: Uuid, asset: Uuid, alt: &str) -> std::result::Result<Value, Error> {
        self.k.run_action(who, "WebPage", page, "place_asset", json!({"asset": asset.to_string(), "alt": alt})).await
    }
}

fn refused_on<T: std::fmt::Debug>(r: std::result::Result<T, Error>, field: &str) {
    assert!(matches!(&r, Err(Error::Validation(e)) if e.iter().any(|f| f.field == field)), "refused on {field}: {r:?}");
}

#[test]
fn website_and_dam() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let url =
        std::env::var("FERRUM_WEBSITE_DAM_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_website_dam_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 16, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
    ferrum_kernel::vault::open(&db, opener(&url), false).await.expect("the vault");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_website::packages().expect("app packages"));
    packages.extend(ferrum_meta::catalog::load_embedded(&[("dam", "package.yaml", DAM_PACKAGE), ("dam", "entities/dam.yaml", DAM_ENTITIES)]).expect("dam"));
    let catalog = Catalog::from_packages(packages).expect("catalog");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    let dam_packages = vec!["dam".to_string()];
    hooks.app("dam", &dam_packages, |h| {
        h.register("MediaAsset", Arc::new(StandIn));
    });
    hooks.own("dam", &dam_packages);
    let website_packages: Vec<String> = ferrum_app_website::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("website", &website_packages, ferrum_app_website::register);
    hooks.own("website", &website_packages);
    let k = Kernel::boot(db, catalog, hooks, KernelSettings::default(), None).await.expect("boot");
    ferrum_domain::maintenance(&k).await.expect("partitions");
    let w = World { k };

    place_asset_records_the_use_once(&w).await;
    a_press_waits_for_the_pages_lock_and_keeps_what_was_saved_meanwhile(&w).await;
    refused_leaves_the_page_and_dam_unchanged(&w).await;
    absent_without_dam(&w).await;
    the_use_is_declared(&w);
}

/// An approved asset becomes the page's last Image block at DAM's address; pressing again, or two presses at once,
/// changes nothing more; another asset adds another block and not a second use of the first.
async fn place_asset_records_the_use_once(w: &World) {
    let ws = w.workspace("damy", &["website", "dam", "website_dam"]).await;
    let (a, b) = (w.asset(&ws, "Logo", "Approved").await, w.asset(&ws, "Team", "Approved").await);
    let page = w.page(&ws, "Home").await;
    let answer = w.place(&ws.editor, page, a, "Our logo").await.expect("placed");
    let url = answer["url"].as_str().unwrap().to_string();
    assert!(url.starts_with("/api/site/damy/dam/w/"), "{answer}");
    let blocks = w.blocks(&ws, page).await;
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert_eq!(
        (blocks[0]["kind"].as_str(), blocks[0]["image"].as_str(), blocks[0]["image_alt"].as_str()),
        (Some("Image"), Some(url.as_str()), Some("Our logo"))
    );
    assert_eq!(w.usages(&ws).await, 1);
    // Again: the same block, the same use.
    assert_eq!(w.place(&ws.editor, page, a, "Our logo").await.expect("again")["url"], json!(url));
    assert_eq!((w.blocks(&ws, page).await.len(), w.usages(&ws).await), (1, 1));
    // Two presses at once for the same asset on a page: still one block and one use.
    let page2 = w.page(&ws, "Team").await;
    let (r1, r2) = tokio::join!(w.place(&ws.editor, page2, b, "The team"), w.place(&ws.editor, page2, b, "The team"));
    assert!(r1.is_ok() || r2.is_ok(), "{r1:?} {r2:?}");
    assert_eq!(w.blocks(&ws, page2).await.len(), 1, "{r1:?} {r2:?}");
    assert_eq!(w.usages(&ws).await, 2);
    // Another asset on the first page: a second block after the first.
    w.place(&ws.editor, page, b, "The team").await.expect("second");
    let blocks = w.blocks(&ws, page).await;
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["image"], json!(url), "the first stays first");
    // The published page draws it where the site draws a picture.
    let site = w.k.hooks.site("website").cloned().unwrap();
    w.k.run_action(&ws.editor, "WebPage", page, "publish", Value::Null).await.expect("published");
    let r = site
        .handle(
            &w.k,
            ferrum_kernel::SiteRequest {
                tenant: ws.tenant,
                user: None,
                method: "GET".into(),
                path: "/_site/home".into(),
                query: Default::default(),
                headers: json!({"x-ferrum-site-origin": "https://www.acme.test"}).as_object().unwrap().clone(),
                body: vec![],
                client_ip: "203.0.113.7".into(),
            },
        )
        .await
        .expect("page");
    let html = String::from_utf8(r.body).unwrap();
    assert!(html.contains(&format!(r#"<img src="{url}" alt="Our logo""#)), "{html}");
}

/// The page's row is locked by someone saving it: a press waits (seen as blocked in `pg_stat_activity`, never a sleep
/// that guesses), and when the save commits the press adds its block after what was saved, losing none of it. Without
/// the lock on the page the press would read the page before the save and write it back over it: one block, the saved
/// one gone. Two layers hold it: the platform's action runner locks the record before the action's code runs, and
/// `src/dam.rs` reads the page again with `get_tx(.., true)`. Taking out only the second is not caught here (the first
/// still holds, proof of 4 Dec); the test proves the behaviour, not which layer gives it.
async fn a_press_waits_for_the_pages_lock_and_keeps_what_was_saved_meanwhile(w: &World) {
    let ws = w.workspace("locked", &["website", "dam", "website_dam"]).await;
    let c = w.asset(&ws, "Logo", "Approved").await;
    let p = w.page(&ws, "Home").await;
    let used_before = w.usages(&ws).await;
    let mut held = w.k.db.tenant_tx(ws.tenant).await.unwrap();
    w.k.get_tx(&ws.editor, &mut held, "WebPage", p, true).await.expect("the test holds the page's row");
    let (k, editor) = (w.k.clone(), ws.editor.clone());
    let press = tokio::spawn(async move { k.run_action(&editor, "WebPage", p, "place_asset", json!({"asset": c.to_string(), "alt": "Held"})).await });
    let mut waiting = false;
    for _ in 0..100 {
        let n: i64 = sqlx::query_scalar("select count(*) from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock'")
            .fetch_one(&w.k.db.pool)
            .await
            .unwrap();
        if n >= 1 {
            waiting = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(waiting && !press.is_finished(), "the press waits for the page");
    w.k.update_tx(&ws.editor, &mut held, "WebPage", p, obj(json!({"blocks": [{"kind": "Text", "text": "Saved meanwhile"}]})), None)
        .await
        .expect("saved meanwhile");
    held.commit().await.unwrap();
    press.await.unwrap().expect("the press goes through once the page is free");
    let blocks = w.blocks(&ws, p).await;
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    assert_eq!(blocks[0]["text"], json!("Saved meanwhile"), "what was saved meanwhile stays first");
    assert_eq!((blocks[1]["kind"].as_str(), blocks[1]["image_alt"].as_str()), (Some("Image"), Some("Held")));
    assert_eq!(w.usages(&ws).await, used_before + 1);
}

/// DAM refusing (a draft asset), the caller unable to read the asset, and a missing description each leave the page and
/// DAM's records as they were.
async fn refused_leaves_the_page_and_dam_unchanged(w: &World) {
    let ws = w.workspace("refused", &["website", "dam", "website_dam"]).await;
    let (draft, ok) = (w.asset(&ws, "Draft", "Draft").await, w.asset(&ws, "Fine", "Approved").await);
    let page = w.page(&ws, "Home").await;
    assert!(w.place(&ws.editor, page, draft, "x").await.is_err(), "DAM refuses an asset that is not approved");
    assert!(w.place(&ws.plain, page, ok, "x").await.is_err(), "someone who may not read assets cannot put one on a page");
    assert!(w.place(&ws.editor, page, Uuid::now_v7(), "x").await.is_err(), "no such asset");
    refused_on(w.place(&ws.editor, page, ok, "  ").await, "alt");
    assert_eq!((w.blocks(&ws, page).await.len(), w.usages(&ws).await), (0, 0));
    // A full page refuses before it is written, and DAM keeps no use of it.
    let blocks: Vec<Value> = (0..60).map(|n| json!({"kind": "Text", "heading": format!("h{n}")})).collect();
    let full = w.k.insert(&ws.editor, "WebPage", obj(json!({"title": "Full", "blocks": blocks}))).await.expect("full page");
    let full = id(&full, "id").unwrap();
    assert!(w.place(&ws.editor, full, ok, "x").await.is_err());
    assert_eq!((w.blocks(&ws, full).await.len(), w.usages(&ws).await), (60, 0), "the use is taken back with the refusal");
}

/// Where DAM is not installed the package is not either: the page has no such action.
async fn absent_without_dam(w: &World) {
    let ws = w.workspace("nodam", &["website"]).await;
    let page = id(&w.k.insert(&ws.editor, "WebPage", obj(json!({"title": "Home"}))).await.unwrap(), "id").unwrap();
    assert!(w.place(&ws.editor, page, Uuid::now_v7(), "x").await.is_err());
    assert!(ws.admin.schema.entity("MediaAsset").is_none());
}

/// What Website calls of DAM is what its package declares, at the version it was built for.
fn the_use_is_declared(w: &World) {
    let catalog = w.k.registry.catalog();
    let uses: Vec<(&str, &str)> = catalog.package("website_dam").unwrap().manifest.uses.iter().map(|u| (u.capability.as_str(), u.version.as_str())).collect();
    assert_eq!(uses, [("dam.media_asset.publish_web", "^0.1")]);
    assert!(ferrum_app_website::CONNECTOR_MANIFEST.contains("packages: [website_dam]"));
}
