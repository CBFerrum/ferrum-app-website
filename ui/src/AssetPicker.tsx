// "Add an image from assets": the approved assets of Digital Assets the person may read, one chosen, described in words,
// and put at the end of the page through the page's own action `place_asset` (the same operation an agent uses). The
// action changes the saved page, so the editor offers it only while nothing is unsaved.

import { useQuery } from "@tanstack/react-query";
import { type KeyboardEvent, useEffect, useRef, useState } from "react";
import { api, docPath, errorMessage, isolate, t } from "@ferrum/client";
import { Button, Dialog, Field, ListSkeleton, StatePanel, toast } from "@ferrum/kit";

interface Asset {
  id: string;
  title: string;
  thumbnail: string | null;
}

export function AssetPicker({ page, onClose, onPlaced }: { page: string; onClose: () => void; onPlaced: () => void }) {
  const [typed, setTyped] = useState("");
  const [q, setQ] = useState("");
  const [chosen, setChosen] = useState<Asset | null>(null);
  const [alt, setAlt] = useState("");
  const [placing, setPlacing] = useState(false);
  const [refused, setRefused] = useState<string | null>(null);
  const list = useRef<HTMLDivElement>(null);

  // The search is asked 250 ms after the last key.
  useEffect(() => {
    const h = setTimeout(() => setQ(typed.trim()), 250);
    return () => clearTimeout(h);
  }, [typed]);

  const assets = useQuery({
    queryKey: ["website", "assets", q],
    queryFn: ({ signal }) =>
      api
        .get<{ rows: Asset[] }>(docPath("MediaAsset"), { fields: "title,thumbnail", filters: JSON.stringify([["status", "=", "Approved"]]), search: q || undefined, limit: 24 }, signal)
        .then((r) => r.rows),
  });

  // Arrow keys move through the options; Enter (a button's own click) chooses.
  const arrows = (e: KeyboardEvent<HTMLDivElement>) => {
    const by = e.key === "ArrowRight" || e.key === "ArrowDown" ? 1 : e.key === "ArrowLeft" || e.key === "ArrowUp" ? -1 : 0;
    if (!by) return;
    const options = [...(list.current?.querySelectorAll<HTMLElement>('[role="option"]') ?? [])];
    const at = options.indexOf(document.activeElement as HTMLElement);
    options[Math.min(options.length - 1, Math.max(0, at + by))]?.focus();
    e.preventDefault();
  };

  const place = async () => {
    if (!chosen || !alt.trim()) return;
    setPlacing(true);
    setRefused(null);
    try {
      await api.post<{ url: string }>(`/api/v1/WebPage/${page}/actions/place_asset`, { asset: chosen.id, alt: alt.trim() });
      toast(t("Added to the page"));
      onPlaced();
      onClose();
    } catch (e) {
      setRefused(errorMessage(e));
    } finally {
      setPlacing(false);
    }
  };

  return (
    <Dialog
      open
      wide
      onClose={onClose}
      title={t("Add an image from assets")}
      footer={
        <>
          <Button onClick={onClose}>{t("Cancel")}</Button>
          <Button variant="primary" loading={placing} disabled={!chosen || !alt.trim()} onClick={() => void place()}>
            {t("Add to the page")}
          </Button>
        </>
      }
    >
      <div className="stack">
        <Field label={t("Search")}>
          <input type="search" value={typed} onChange={(e) => setTyped(e.target.value)} />
        </Field>
        {assets.isPending ? (
          <ListSkeleton rows={4} />
        ) : assets.isError ? (
          <StatePanel kind="failed" error={assets.error} onRetry={() => void assets.refetch()} />
        ) : assets.data.length === 0 ? (
          <StatePanel kind="empty" title={q ? t("No approved asset matches") : t("No approved assets")} />
        ) : (
          // eslint-disable-next-line jsx-a11y/interactive-supports-focus
          <div ref={list} role="listbox" aria-label={t("Add an image from assets")} className="ws-assets" onKeyDown={arrows}>
            {assets.data.map((a) => (
              <button key={a.id} type="button" role="option" aria-selected={chosen?.id === a.id} className="ws-asset" onClick={() => setChosen(a)}>
                {a.thumbnail ? <img src={a.thumbnail} alt="" loading="lazy" /> : <span aria-hidden="true">🖼</span>}
                <span>{isolate(a.title)}</span>
              </button>
            ))}
          </div>
        )}
        {chosen && (
          <Field label={t("What the picture shows")}>
            <input type="text" maxLength={300} required value={alt} onChange={(e) => setAlt(e.target.value)} />
          </Field>
        )}
        {refused && (
          <p className="field-error" role="alert">
            {refused}
          </p>
        )}
      </div>
    </Dialog>
  );
}
