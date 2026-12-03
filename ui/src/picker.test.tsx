// @vitest-environment jsdom
// Without Forms installed the editor offers no Form block and a Form block already there says it shows nothing; with
// Forms, the form's address is typed with the published forms the person can see offered.

import { afterEach, describe, expect, it, vi } from "vitest";
import { button, fakeServer, open, press, settle, type } from "./mount";

afterEach(() => vi.unstubAllGlobals());

const page = { id: "p1", version: 1, title: "Contact", slug: "contact", blocks: [{ kind: "Form", form: "contact" }] };

describe("the form picker", () => {
  it("form_picker_hidden_when_forms_absent", async () => {
    const s = fakeServer({ forms: false });
    s.answers["/api/v1/WebPage/p1"] = page;
    s.answers["/api/app/website/preview/p1"] = { title: "Contact", html: "" };
    const app = await open("/e/WebPage/p1");
    const kinds = [...app.host.querySelectorAll("#ws-add option")].map((o) => o.textContent);
    expect(kinds).not.toContain("Form");
    expect(app.host.textContent).toContain("Forms is not installed: this block shows nothing.");
    expect(app.host.querySelector("datalist")).toBeNull();
    expect(s.asked.some((a) => a.path === "/api/v1/Form")).toBe(false);
    await app.close();
  });

  it("offers the published forms the person can see", async () => {
    const s = fakeServer({ forms: true });
    s.answers["/api/v1/WebPage/p1"] = page;
    s.answers["/api/app/website/preview/p1"] = { title: "Contact", html: "" };
    s.answers["/api/v1/Form"] = { rows: [{ id: "f1", slug: "contact", title: "Contact us" }] };
    const app = await open("/e/WebPage/p1");
    expect([...app.host.querySelectorAll("#ws-add option")].map((o) => o.textContent)).toContain("Form");
    expect([...app.host.querySelectorAll("datalist option")].map((o) => o.getAttribute("value"))).toEqual(["contact"]);
    await app.close();
  });
});

const dpage = { id: "p1", version: 1, title: "Home", slug: "home", blocks: [{ kind: "Text", heading: "Hi", text: "Hello" }] };
const rows = [
  { id: "a1", title: "Logo", thumbnail: "/files/f1" },
  { id: "a2", title: "Team", thumbnail: null },
];

function dam(rowsAnswer: unknown = { rows }) {
  const s = fakeServer({ dam: true });
  s.answers["/api/v1/WebPage/p1"] = dpage;
  s.answers["/api/app/website/preview/p1"] = { title: "Home", html: "" };
  s.answers["/api/v1/MediaAsset"] = rowsAnswer;
  return s;
}

// A native <dialog> may be missing in the test's DOM: open it as a modal would.
const dialogs = HTMLDialogElement.prototype as unknown as { showModal?: () => void; close?: () => void };
dialogs.showModal ??= function (this: HTMLDialogElement) { this.setAttribute("open", ""); };
dialogs.close ??= function (this: HTMLDialogElement) { this.removeAttribute("open"); };

// Under load the editor's metadata can arrive after the page: wait for the button as a person would.
const ready = async (host: Element) => {
  for (let i = 0; i < 100 && !button(host, "Add an image from assets"); i++) await settle(5);
};

const choose = async (title: string) => press([...document.querySelectorAll('[role="option"]')].find((o) => o.textContent?.includes(title)));

describe("the asset picker", () => {
  it("dam_hidden_when_absent", async () => {
    const s = fakeServer({});
    s.answers["/api/v1/WebPage/p1"] = dpage;
    s.answers["/api/app/website/preview/p1"] = { title: "Home", html: "" };
    const app = await open("/e/WebPage/p1");
    await settle(40);
    expect(button(app.host, "Add an image from assets")).toBeUndefined();
    expect(s.asked.some((a) => a.path === "/api/v1/MediaAsset")).toBe(false);
    await app.close();
  }, 60000);

  it("lists_only_approved_assets_and_places_the_chosen_one", async () => {
    const s = dam();
    s.answers["POST /api/v1/WebPage/p1/actions/place_asset"] = () => ({ url: "/api/site/acme/dam/w/u1" });
    const app = await open("/e/WebPage/p1");
    await ready(app.host);
    await press(button(app.host, "Add an image from assets"));
    const asked = s.asked.find((a) => a.path === "/api/v1/MediaAsset");
    expect(JSON.parse(new URLSearchParams(asked?.query).get("filters") ?? "null")).toEqual([["status", "=", "Approved"]]);
    expect(document.querySelectorAll('[role="option"]')).toHaveLength(2);
    await choose("Logo");
    expect(document.querySelector('[role="option"][aria-selected="true"]')?.textContent).toContain("Logo");
    await type(document.querySelector('dialog input[type="text"]'), "Our logo");
    const pages = () => s.asked.filter((a) => a.method === "GET" && a.path === "/api/v1/WebPage/p1").length;
    const before = pages();
    await press(button(document.body, "Add to the page"));
    const posts = s.asked.filter((a) => a.method === "POST" && a.path === "/api/v1/WebPage/p1/actions/place_asset");
    expect(posts.map((p) => p.body)).toEqual([{ asset: "a1", alt: "Our logo" }]);
    await settle(10);
    expect(pages()).toBeGreaterThan(before);
    await app.close();
  }, 60000);

  it("no_approved_assets_says_so", async () => {
    dam({ rows: [] });
    const app = await open("/e/WebPage/p1");
    await ready(app.host);
    await press(button(app.host, "Add an image from assets"));
    expect(document.body.textContent).toContain("No approved assets");
    await app.close();
  }, 60000);

  it("a_refusal_is_shown_and_the_dialog_stays", async () => {
    const s = dam();
    s.answers["POST /api/v1/WebPage/p1/actions/place_asset"] = () => ({ refused: 422, message: "the asset's web address is not one this site shows" });
    const app = await open("/e/WebPage/p1");
    await ready(app.host);
    await press(button(app.host, "Add an image from assets"));
    await choose("Team");
    await type(document.querySelector('dialog input[type="text"]'), "The team");
    await press(button(document.body, "Add to the page"));
    expect(document.querySelector("dialog")?.textContent).toContain("the asset's web address is not one this site shows");
    expect(document.querySelector("dialog")?.hasAttribute("open")).toBe(true);
    await app.close();
  }, 60000);

  it("unsaved_changes_switch_the_button_off", async () => {
    dam();
    const app = await open("/e/WebPage/p1");
    await ready(app.host);
    expect(button(app.host, "Add an image from assets")?.hasAttribute("disabled")).toBe(false);
    const title = [...app.host.querySelectorAll("label.field-label")].find((l) => l.textContent?.trim() === "Title");
    await type(document.getElementById(title?.getAttribute("for") ?? ""), "Changed");
    const b = button(app.host, "Add an image from assets");
    expect(b?.hasAttribute("disabled")).toBe(true);
    expect(b?.getAttribute("title")).toBe("Save first");
    await app.close();
  }, 60000);
});
