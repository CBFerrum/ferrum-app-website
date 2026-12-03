//! Website and Digital Assets (the `website_dam` package). `place_asset {asset, alt}` puts an approved asset on a page
//! as its last block: DAM's `publish_web` (called through the platform's gate as Website, in this transaction) records
//! the use and gives the address that serves the approved version while the asset stays approved and within its
//! rights, and the page gets an Image block showing it. Where DAM is not installed the package is not either, so the
//! action is absent; where DAM refuses (not approved, no such asset) nothing of the page or the use is kept.

use crate::pages::{BLOCK_FIELDS, BLOCKS_MAX};
use crate::site::{image_ok, workspace};
use async_trait::async_trait;
use ferrum_domain::util::{id, rows, s};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Doc, DocHook, Error, HookCtx, Result};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const PACKAGE: &str = "website_dam";
/// DAM's operation this package uses: declared in `packages/website_dam/package.yaml` with the version it was built for.
pub(crate) const PUBLISH_WEB: &str = "dam.media_asset.publish_web";

pub(crate) struct DamHook;

#[async_trait]
impl DocHook for DamHook {
    fn name(&self) -> &'static str {
        "website.dam"
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        if name != "place_asset" {
            return Ok(None);
        }
        place_asset(hc, doc, params).await.map(Some)
    }
}

async fn place_asset(hc: &mut HookCtx<'_>, doc: &Doc, params: &Value) -> Result<Value> {
    let page = id(doc, "id").ok_or_else(|| Error::internal("a page without an id"))?;
    let asset: Uuid = params.get("asset").and_then(Value::as_str).and_then(|a| a.parse().ok()).ok_or_else(|| Error::field("asset", "choose an asset"))?;
    let alt = params.get("alt").and_then(Value::as_str).map(str::trim).filter(|a| !a.is_empty()).ok_or_else(|| Error::field("alt", "describe the picture"))?;
    if alt.chars().count() > 300 {
        return Err(Error::field("alt", "is 300 letters at most"));
    }
    // The caller must be able to read the asset: DAM's operation runs as the system for them, so what they may put on
    // their page is checked here, with their own rights.
    hc.kernel.get_tx(hc.ctx, hc.tx, "MediaAsset", asset, false).await?;
    // The page's blocks as they are now, locked: two presses at once add one block each in turn, never lose one.
    let page_now = hc.kernel.get_tx(hc.ctx, hc.tx, "WebPage", page, true).await?;
    let ws = workspace(hc.tx, hc.ctx.tenant).await?;
    let placement = format!("Website: /{}", s(&page_now, "slug").unwrap_or_default());
    let ask = Invocation::new(PUBLISH_WEB, json!({"id": asset.to_string(), "params": {"placement": placement}})).key(format!("page:{page}:{asset}"));
    // A refusal (not approved, not found, DAM absent or at another version) takes back all the call wrote.
    let answer = hc.kernel.call_tx(&crate::keys::handle(hc.kernel)?, hc.ctx, hc.tx, &ask).await?;
    let url = answer.result.get("url").and_then(Value::as_str).map(str::to_string).ok_or_else(|| Error::internal("DAM answered without an address"))?;
    // Only an address this site draws is placed; otherwise the whole action is undone (the usage with it).
    if !image_ok(&url, &ws.slug) {
        return Err(Error::Invalid("the asset's web address is not one this site shows".into()));
    }
    let mut blocks: Vec<Value> = rows(&page_now, "blocks")
        .into_iter()
        .map(|bl| Value::Object(bl.into_iter().filter(|(k, v)| BLOCK_FIELDS.contains(&k.as_str()) && !v.is_null()).collect()))
        .collect();
    let already = blocks.last().is_some_and(|l| l.get("kind") == Some(&json!("Image")) && l.get("image") == Some(&json!(url)));
    if !already {
        if blocks.len() >= BLOCKS_MAX {
            return Err(Error::field("blocks", format!("a page has at most {BLOCKS_MAX} blocks")));
        }
        blocks.push(json!({"kind": "Image", "image": url, "image_alt": alt}));
        let mut patch = Doc::new();
        patch.insert("blocks".into(), Value::Array(blocks));
        hc.kernel.update_tx(hc.ctx, hc.tx, "WebPage", page, patch, None).await?;
    }
    Ok(json!({"url": url}))
}
