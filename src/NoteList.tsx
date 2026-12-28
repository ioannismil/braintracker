import { memo } from "react";
import type { EntrySummary } from "./api";
import { shortWhen } from "./format";
import Snippet from "./Snippet";

export type NoteGroup = { label: string; items: EntrySummary[] };

type RowProps = {
  e: EntrySummary;
  active: boolean;
  /** Today's date: the time shown depends on it. */
  day: string;
  onOpen: (id: number) => void;
};

/** Every refresh brings new objects for all notes, so rows are compared by what they show. */
const sameRow = (a: RowProps, b: RowProps) =>
  a.active === b.active &&
  a.day === b.day &&
  a.onOpen === b.onOpen &&
  a.e.id === b.e.id &&
  a.e.title === b.e.title &&
  a.e.snippet === b.e.snippet &&
  a.e.pinned === b.e.pinned &&
  a.e.updatedAt === b.e.updatedAt &&
  a.e.tags.join() === b.e.tags.join();

const Row = memo(function Row({ e, active, onOpen }: RowProps) {
  return (
    <button className={`row ${active ? "active" : ""}`} onClick={() => onOpen(e.id)}>
      <div className="row-top">
        <span className="row-title">
          {e.pinned && <span className="pin-dot">●</span>}
          {e.title.trim() || <em>Untitled</em>}
        </span>
        <span className="row-when">{shortWhen(e.updatedAt)}</span>
      </div>
      {e.snippet && (
        <div className="row-snippet">
          <Snippet text={e.snippet} />
        </div>
      )}
      {e.tags.length > 0 && (
        <div className="row-tags">
          {e.tags.slice(0, 4).map((t) => (
            <span key={t}>#{t}</span>
          ))}
        </div>
      )}
    </button>
  );
}, sameRow);

/**
 * The sidebar's notes. Memoized, as is each row: with thousands of notes, redrawing them on
 * every key typed in a note makes typing lag.
 */
export default memo(function NoteList({
  groups,
  activeId,
  day,
  onOpen,
}: {
  groups: NoteGroup[];
  activeId: number | null;
  day: string;
  onOpen: (id: number) => void;
}) {
  return groups.map((g) => (
    <section key={g.label}>
      <h3 className="group">{g.label}</h3>
      {g.items.map((e) => (
        <Row key={e.id} e={e} active={activeId === e.id} day={day} onOpen={onOpen} />
      ))}
    </section>
  ));
});
