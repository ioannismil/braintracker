import DOMPurify from "dompurify";

/**
 * Cleans a rendered note's HTML. Besides DOMPurify's usual cleaning (no scripts, no event
 * handlers), a cleaned note never loads anything from the web by itself, so offline mode holds:
 *
 * - a web image's address is moved from `src` to `data-remote` (markdown.ts puts it back once
 *   it knows offline mode is off);
 * - every other web address something would load on its own is removed: `srcset`, video and
 *   audio sources, SVG references, `url(…)` in inline styles, and `<style>` blocks.
 *
 * Links (`<a href>`) are kept: they only open when clicked, in the browser.
 * `localBase` is where pasted screenshots are served from; those always load.
 */
export function sanitizeNoteHtml(html: string, localBase: string): string {
  activeBase = localBase;
  return DOMPurify.sanitize(html, { FORBID_TAGS: ["style"], FORBID_ATTR: ["srcset"], ALLOWED_URI_REGEXP: URIS });
}

/**
 * DOMPurify's usual safe addresses, plus btimg: (where Linux and macOS serve pasted
 * screenshots, see images.ts).
 */
const URIS = /^(?:(?:(?:f|ht)tps?|mailto|tel|callto|sms|cid|xmpp|matrix|btimg):|[^a-z]|[a-z+.\-]+(?:[^a-z+.\-:]|$))/i;

let activeBase = "";

/** http://, https:// or protocol-relative //: anything that reaches past this device. */
const WEB = /^\s*(?:https?:)?\/\//i;
/** CSS that can fetch: url(…), image-set(…), @import. */
const CSS_FETCH = /url\s*\(|image-set\s*\(|@import/i;
/** Attributes that make an element load an address without a click. */
const LOADING_ATTRS = ["src", "href", "xlink:href", "poster", "background", "data", "action", "formaction"];

DOMPurify.addHook("afterSanitizeAttributes", (n) => {
  if (n.nodeType !== 1) return; // elements only
  const node = n as Element;
  const tag = node.tagName.toLowerCase();
  for (const attr of LOADING_ATTRS) {
    const value = node.getAttribute(attr);
    if (value === null || !WEB.test(value) || value.startsWith(activeBase)) continue;
    if (tag === "a" && attr === "href") continue; // opens only when clicked
    if (tag === "img" && attr === "src") node.setAttribute("data-remote", value.trim());
    node.removeAttribute(attr);
  }
  const style = node.getAttribute("style");
  if (style !== null && CSS_FETCH.test(style)) node.removeAttribute("style");
});
