import { useEffect, useMemo, useRef, useState } from "react";
import { api, parseTags, type TagCount } from "./api";

/**
 * Settings → Tags: every tag with how many notes have it. Rename one (renaming to a tag that
 * already exists merges the two) or remove it from all its notes. Notes in the trash change
 * too, and the change syncs to a paired phone like any edit.
 */
export default function Tags() {
  const [tags, setTags] = useState<TagCount[] | null>(null);
  const [filter, setFilter] = useState("");
  const [editing, setEditing] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [msg, setMsg] = useState("");
  const inputRef = useRef<HTMLInputElement>(null);

  const load = () => api.listTags().then(setTags).catch((e) => setMsg(`Couldn’t load the tags: ${e}`));
  useEffect(() => {
    load();
  }, []);
  useEffect(() => {
    if (editing) inputRef.current?.select();
  }, [editing]);

  const shown = useMemo(() => {
    const f = filter.trim().toLowerCase().replace(/^#/, "");
    return (tags ?? []).filter((t) => t.tag.includes(f));
  }, [tags, filter]);

  const notes = (n: number) => (n === 1 ? "1 note" : `${n} notes`);

  const startRename = (tag: string) => {
    setMsg("");
    setEditing(tag);
    setName(tag);
  };

  const rename = async (from: string) => {
    const to = parseTags(name)[0] ?? "";
    setEditing(null);
    if (!to || to === from) return;
    const into = tags?.find((t) => t.tag === to);
    if (into && !confirm(`#${to} already exists (${notes(into.count)}). Merge #${from} into it?`)) return;
    try {
      const n = await api.renameTag(from, to);
      setMsg(into ? `Merged #${from} into #${to} (${notes(n)}).` : `Renamed #${from} to #${to} (${notes(n)}).`);
    } catch (e) {
      setMsg(`Couldn’t rename #${from}: ${e}`);
    }
    load();
  };

  const remove = async (t: TagCount) => {
    if (!confirm(`Remove #${t.tag} from ${notes(t.count)}? The notes themselves stay.`)) return;
    try {
      const n = await api.deleteTag(t.tag);
      setMsg(`Removed #${t.tag} from ${notes(n)}.`);
    } catch (e) {
      setMsg(`Couldn’t remove #${t.tag}: ${e}`);
    }
    load();
  };

  return (
    <div className="setting block tags-admin">
      <p>
        Rename a tag to fix it everywhere at once. Rename it to a tag you already have to merge the two, like{" "}
        <code>k8s</code> into <code>kubernetes</code>.
      </p>
      {tags && tags.length > 8 && (
        <input
          className="tags-filter"
          type="search"
          placeholder="Find a tag"
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
          spellCheck={false}
        />
      )}
      <div className="tags-list" role="list">
        {shown.map((t) => (
          <div key={t.tag} className="tags-row" role="listitem">
            {editing === t.tag ? (
              <form
                className="tags-edit"
                onSubmit={(e) => {
                  e.preventDefault();
                  rename(t.tag);
                }}
              >
                <span className="hash">#</span>
                <input
                  ref={inputRef}
                  value={name}
                  aria-label={`New name for #${t.tag}`}
                  onChange={(e) => setName(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Escape") {
                      e.stopPropagation(); // closes this, not Settings
                      setEditing(null);
                    }
                  }}
                  spellCheck={false}
                />
                <button className="primary small" type="submit">
                  Save
                </button>
                <button className="tool" type="button" onClick={() => setEditing(null)}>
                  Cancel
                </button>
              </form>
            ) : (
              <>
                <span className="tags-name">#{t.tag}</span>
                <span className="tags-count">{notes(t.count)}</span>
                <button className="tool" onClick={() => startRename(t.tag)}>
                  Rename
                </button>
                <button className="tool tags-remove" onClick={() => remove(t)} aria-label={`Remove #${t.tag}`}>
                  Remove
                </button>
              </>
            )}
          </div>
        ))}
        {tags && !tags.length && <p className="hint">No tags yet. Add some to a note, below its title.</p>}
        {tags && tags.length > 0 && !shown.length && <p className="hint">No tag matches “{filter}”.</p>}
      </div>
      {msg && <p className="msg">{msg}</p>}
    </div>
  );
}
