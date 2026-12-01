import { convertFileSrc, invoke } from "@tauri-apps/api/core";

/**
 * Pasted images are served by the Rust side's custom "btimg" protocol: http://btimg.localhost/
 * on Windows and Android, btimg://localhost/ on Linux and macOS.
 */
export const IMG_BASE = convertFileSrc("", "btimg");

/**
 * Screenshots and attached files are both stored in the images folder and referenced as
 * `](img:<file>)`: a screenshot as `![…](img:<file>)`, an attached file as a link,
 * `[📎 report.pdf](img:<file>)`.
 */
const IMG_REF = /\]\(img:([A-Za-z0-9._-]+)\)/g;
const SCREENSHOT_REF = /!\[[^\]]*\]\(img:([A-Za-z0-9._-]+)\)/g;

/** Largest file that can be attached (the same limit as lib.rs: sync moves files in one piece). */
export const MAX_ATTACHMENT = 50 * 1024 * 1024;

/** Point img: references at the image server for rendering. */
export function resolveImages(markdown: string): string {
  return markdown.replace(IMG_REF, `](${IMG_BASE}$1)`);
}

/** The screenshots a note shows (not its attached files). */
export function imageNames(markdown: string): string[] {
  return [...markdown.matchAll(SCREENSHOT_REF)].map((m) => m[1]);
}

const isImage = (f: File) => /^image\/(png|jpeg|gif|webp|bmp)$/.test(f.type);

/** Files in a paste or drop: screenshots and any other file. */
export function droppedFiles(dt: DataTransfer | null): File[] {
  if (!dt) return [];
  const files: File[] = [];
  for (const item of Array.from(dt.items ?? [])) {
    if (item.kind === "file") {
      const f = item.getAsFile();
      if (f) files.push(f);
    }
  }
  if (!files.length) files.push(...Array.from(dt.files ?? []));
  return files;
}

const IS_LINUX = /Linux/.test(navigator.userAgent) && !/Android/.test(navigator.userAgent);

/**
 * Pasted screenshots the app reads from the clipboard itself. On Linux, WebKitGTK hands a
 * pasted image to the page as an empty file (2.54), or not at all (the older one in the
 * AppImage): then the paste has no files and no text.
 */
const onClipboard = new WeakSet<File>();

/** Files in a paste: like droppedFiles, with screenshots WebKitGTK left out read from the clipboard. */
export function pastedFiles(dt: DataTransfer | null): File[] {
  const files = droppedFiles(dt);
  // TEMP diagnostics
  invoke("debug_log", {
    msg: `paste types=${JSON.stringify(Array.from(dt?.types ?? []))} items=${JSON.stringify(Array.from(dt?.items ?? []).map((i) => i.kind + ":" + i.type))} files=${JSON.stringify(files.map((f) => f.type + ":" + f.size))} text=${JSON.stringify((dt?.getData("text/plain") ?? "").slice(0, 80))} ua=${navigator.userAgent}`,
  }).catch(() => {});
  for (const f of files) if (isImage(f) && f.size === 0) onClipboard.add(f);
  if (IS_LINUX && dt && !files.length && !dt.getData("text/plain") && !dt.getData("text/html")) {
    const f = new File([], "screenshot.png", { type: "image/png" });
    onClipboard.add(f);
    files.push(f);
  }
  return files;
}

/** The stored file name, or null for a paste from a clipboard that had no image after all. */
async function saveImage(file: File): Promise<string | null> {
  if (onClipboard.has(file)) return invoke<string | null>("paste_clipboard_image");
  const ext = (file.type.split("/")[1] || "png").replace("jpeg", "jpg");
  const bytes = new Uint8Array(await file.arrayBuffer());
  return invoke<string>("save_image", bytes, { headers: { "x-ext": ext } });
}

async function saveAttachment(file: File): Promise<string> {
  const bytes = new Uint8Array(await file.arrayBuffer());
  return invoke<string>("save_attachment", bytes, { headers: { "x-name": encodeURIComponent(file.name || "file") } });
}

/** The text shown for an attached file: its name, without characters that would end the link. */
const label = (f: File) => (f.name || "file").replace(/[[\]\r\n]/g, "");

/** Markdown for each file: screenshots shown in the note, other files attached. */
async function markdownFor(files: File[]): Promise<string[]> {
  const refs = await Promise.all(
    files.map(async (f) => {
      if (isImage(f)) {
        const name = await saveImage(f);
        return name && `![screenshot](img:${name})`;
      }
      if (f.size > MAX_ATTACHMENT) throw new Error(`${f.name} is larger than 50 MB, too big to attach.`);
      return `[📎 ${label(f)}](img:${await saveAttachment(f)})`;
    }),
  );
  return refs.filter((r): r is string => !!r);
}

/**
 * Saves files from a paste, drop or file picker and inserts Markdown references at the
 * textarea's caret: screenshots shown in the note, other files attached.
 * Returns the textarea's new value, or null if there were no files.
 */
export async function insertFiles(ta: HTMLTextAreaElement, files: File[]): Promise<string | null> {
  if (!files.length) return null;
  const start = ta.selectionStart;
  const end = ta.selectionEnd;
  const refs = await markdownFor(files);
  if (!refs.length) return null;
  const before = ta.value.slice(0, start);
  const lead = before && !before.endsWith("\n") ? "\n" : "";
  const text = lead + refs.join("\n") + "\n";
  ta.setRangeText(text, start, end, "end");
  ta.focus();
  return ta.value;
}
