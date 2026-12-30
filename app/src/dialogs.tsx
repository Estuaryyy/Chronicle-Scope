import { useState } from 'react';
import { noValue, OPS, type Op, type UiCond, type UiGroup } from './filter';

// ---------------------------------------------------------------- filter editor

function GroupView(p: { g: UiGroup; columns: string[]; depth: number; onChange(g: UiGroup): void; onRemove?: () => void }) {
  const { g } = p;
  const setItem = (i: number, item: UiGroup | UiCond | null) => {
    const items = g.items.slice();
    if (item) items[i] = item;
    else items.splice(i, 1);
    p.onChange({ ...g, items });
  };
  return (
    <div className="fgroup">
      <div className="fghead">
        <select value={(g.not ? 'n' : '') + g.kind} onChange={(e) => p.onChange({ ...g, not: e.target.value.startsWith('n'), kind: e.target.value.endsWith('or') ? 'or' : 'and' })}>
          <option value="and">And</option>
          <option value="or">Or</option>
          <option value="nand">Not And</option>
          <option value="nor">Not Or</option>
        </select>
        <button onClick={() => p.onChange({ ...g, items: [...g.items, { kind: 'cond', col: 0, op: 'contains', value: '' }] })}>+ Condition</button>
        {p.depth < 4 && <button onClick={() => p.onChange({ ...g, items: [...g.items, { kind: 'and', not: false, items: [] }] })}>+ Group</button>}
        {p.onRemove && (
          <button className="x" onClick={p.onRemove}>
            {'\u00D7'}
          </button>
        )}
      </div>
      {g.items.map((it, i) =>
        it.kind === 'cond' ? (
          <div className="fcond" key={i}>
            <select value={it.col ?? -1} onChange={(e) => setItem(i, { ...it, col: +e.target.value < 0 ? null : +e.target.value })}>
              <option value={-1}>Any column</option>
              {p.columns.map((c, ci) => (
                <option key={ci} value={ci}>
                  {c}
                </option>
              ))}
            </select>
            <select value={it.op} onChange={(e) => setItem(i, { ...it, op: e.target.value as Op })}>
              {OPS.map((o) => (
                <option key={o.id} value={o.id}>
                  {o.label}
                </option>
              ))}
            </select>
            <input value={it.value} disabled={noValue(it.op)} spellCheck={false} autoFocus={it.value === ''} onChange={(e) => setItem(i, { ...it, value: e.target.value })} />
            <button className="x" onClick={() => setItem(i, null)}>
              {'\u00D7'}
            </button>
          </div>
        ) : (
          <GroupView key={i} g={it} columns={p.columns} depth={p.depth + 1} onChange={(n) => setItem(i, n)} onRemove={() => setItem(i, null)} />
        ),
      )}
      {!g.items.length && <div className="dim fempty">No conditions</div>}
    </div>
  );
}

export function FilterEditor(p: { initial: UiGroup; columns: string[]; onApply(g: UiGroup): void; onClose(): void }) {
  const [g, setG] = useState(p.initial);
  return (
    <div
      className="overlay"
      onMouseDown={(e) => e.target === e.currentTarget && p.onClose()}
      onKeyDown={(e) => {
        if (e.key === 'Escape') p.onClose();
        if (e.key === 'Enter' && e.ctrlKey) p.onApply(g);
      }}
    >
      <div className="dialog editor">
        <div className="dtitle">
          <span>Filter Editor</span>
          <button className="x" onClick={p.onClose}>
            {'\u00D7'}
          </button>
        </div>
        <div className="ebody">
          <GroupView g={g} columns={p.columns} depth={0} onChange={setG} />
        </div>
        <div className="dfoot">
          <span className="dim">Ctrl+Enter to apply</span>
          <span className="btns">
            <button onClick={() => setG({ kind: 'and', not: false, items: [] })}>Clear</button>
            <button onClick={p.onClose}>Cancel</button>
            <button className="primary" onClick={() => p.onApply(g)}>
              Apply
            </button>
          </span>
        </div>
      </div>
    </div>
  );
}

const count = (n: number) => n.toLocaleString('en-US');

/** Side panel listing the groups of the grouped column; a click shows one group. */
export function GroupPanel(p: {
  column: string;
  values: [string, number][] | null;
  capped: boolean;
  selected: string | null;
  onPick(value: string | null): void;
  onClose(): void;
}) {
  const [find, setFind] = useState('');
  const needle = find.toLowerCase();
  const all = p.values ?? [];
  const shown = needle ? all.filter((v) => v[0].toLowerCase().includes(needle)) : all;
  const total = all.reduce((s, v) => s + v[1], 0);
  return (
    <div className="gpanel">
      <div className="gtitle">
        <span title={p.column}>Grouped by {p.column}</span>
        <button className="x" title="Stop grouping" onClick={p.onClose}>
          {'\u00D7'}
        </button>
      </div>
      <div className="vfind">
        <input placeholder="Find a group" spellCheck={false} value={find} onChange={(e) => setFind(e.target.value)} />
      </div>
      <div className="vlist">
        {p.values === null && <div className="dim vnote">Counting groups{'\u2026'}</div>}
        {p.capped && <div className="dim vnote">More than 50,000 groups. Pick a column with fewer different values.</div>}
        {p.values !== null && !p.capped && (
          <div className={`vrow${p.selected === null ? ' on' : ''}`} onClick={() => p.onPick(null)}>
            <span className="vtext">All groups ({count(all.length)})</span>
            <span className="vcount">{count(total)}</span>
          </div>
        )}
        {shown.slice(0, 2000).map(([v, n]) => (
          <div key={v} className={`vrow${p.selected === v ? ' on' : ''}`} title={v} onClick={() => p.onPick(v)}>
            <span className={`vtext${v ? '' : ' dim'}`}>{v || '(empty)'}</span>
            <span className="vcount">{count(n)}</span>
          </div>
        ))}
        {shown.length > 2000 && <div className="dim vnote">Showing the 2,000 largest of {count(shown.length)} groups.</div>}
      </div>
    </div>
  );
}
