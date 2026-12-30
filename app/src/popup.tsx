import { useEffect, useMemo, useRef, useState } from 'react';
import { noValue, OPS, type Op } from './filter';

const count = (n: number) => n.toLocaleString('en-US');
const MONTHS = ['January', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September', 'October', 'November', 'December'];

export interface PopupData {
  values: [string, number][];
  capped: boolean;
  /** Rows per day for a timestamp column, null for any other column. */
  days: [string, number][] | null;
  /** The timestamps give a time of day (not only a date). */
  clock?: boolean;
  /** Earliest and latest timestamp of the column, as `YYYY-MM-DDThh:mm:ss`. */
  span?: [string, string] | null;
}

/** One end of a saved range (`2026-12-30 12:00`) as the value of a date-and-time input. */
function toInput(text: string, end: boolean): string {
  const m = /^(\d{4}-\d\d-\d\d)(?:[ T](\d\d:\d\d(?::\d\d)?))?$/.exec(text.trim());
  return m ? `${m[1]}T${m[2] ?? (end ? '23:59:59' : '00:00')}` : '';
}

interface Node {
  /** `2026`, `2026-01` or `2026-01-31`. */
  id: string;
  label: string;
  rows: number;
  /** Every day under this node. */
  days: string[];
  kids: Node[];
}

function dateTree(days: [string, number][]): Node[] {
  const years: Node[] = [];
  for (const [day, rows] of days) {
    const y = day.slice(0, 4);
    const m = day.slice(0, 7);
    let yn = years[years.length - 1];
    if (!yn || yn.id !== y) years.push((yn = { id: y, label: y, rows: 0, days: [], kids: [] }));
    let mn = yn.kids[yn.kids.length - 1];
    if (!mn || mn.id !== m) yn.kids.push((mn = { id: m, label: MONTHS[+day.slice(5, 7) - 1] ?? m, rows: 0, days: [], kids: [] }));
    mn.kids.push({ id: day, label: day.slice(8), rows, days: [day], kids: [] });
    for (const n of [yn, mn]) {
      n.rows += rows;
      n.days.push(day);
    }
  }
  return years;
}

/** The shortest list of years, months and days that covers exactly the picked days. */
function compact(tree: Node[], picked: Set<string>): string[] {
  const out: string[] = [];
  const walk = (n: Node) => {
    const on = n.days.filter((d) => picked.has(d)).length;
    if (on === 0) return;
    if (on === n.days.length) out.push(n.id);
    else n.kids.forEach(walk);
  };
  tree.forEach(walk);
  return out;
}

function Tick(p: { state: 'on' | 'off' | 'some'; onChange(): void }) {
  const ref = useRef<HTMLInputElement>(null);
  useEffect(() => {
    if (ref.current) ref.current.indeterminate = p.state === 'some';
  }, [p.state]);
  return <input ref={ref} type="checkbox" checked={p.state === 'on'} onChange={p.onChange} />;
}

/**
 * The filter of one column, opened under its header: tick values (or years,
 * months and days of a timestamp column) to keep only those rows, or set a
 * text condition. Ticks apply at once on small files; large files wait for Apply.
 */
export function FilterPopup(p: {
  column: string;
  x: number;
  y: number;
  data: PopupData | null;
  picked: { values: string[]; dates: string[] };
  text: { op: Op; value: string };
  live: boolean;
  onPick(values: string[], dates: string[]): void;
  onText(op: Op, value: string): void;
  onClear(): void;
  onClose(): void;
}) {
  const [tab, setTab] = useState<'values' | 'text'>('values');
  const [find, setFind] = useState('');
  const [values, setValues] = useState(() => new Set(p.picked.values));
  const [days, setDays] = useState<Set<string> | null>(null);
  const [open, setOpen] = useState<Set<string>>(new Set());
  const [op, setOp] = useState<Op>(p.text.op);
  const [value, setValue] = useState(p.text.value);
  const [dirty, setDirty] = useState(false);
  const timer = useRef(0);
  // A from-to range by date and time, kept apart from the ticked days.
  const saved = p.picked.dates.find((d) => d.includes('..'))?.split('..') ?? [];
  const [from, setFrom] = useState(() => toInput(saved[0] ?? '', false));
  const [to, setTo] = useState(() => toInput(saved[1] ?? '', true));
  const applyRange = () => {
    const span = p.data?.span;
    const a = (from || span?.[0] || '').replace('T', ' ');
    const b = (to || span?.[1] || '').replace('T', ' ');
    if (!a || !b || (!from && !to)) return;
    window.clearTimeout(timer.current);
    setValues(new Set());
    setDays(new Set());
    setDirty(false);
    p.onPick([], [`${a}..${b}`]);
  };

  const tree = useMemo(() => (p.data?.days ? dateTree(p.data.days) : null), [p.data]);
  // Dates picked earlier, as the days they cover; years open when there are few.
  useEffect(() => {
    if (!tree) return;
    const all = tree.flatMap((y) => y.days);
    setDays(new Set(all.filter((d) => p.picked.dates.some((x) => !x.includes('..') && (d === x || d.startsWith(x + '-'))))));
    setOpen(new Set(tree.length <= 3 ? tree.flatMap((y) => [y.id, ...(y.kids.length <= 3 ? y.kids.map((m) => m.id) : [])]) : []));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [tree]);

  const emit = (v: Set<string>, d: Set<string> | null) => {
    const list = p.data?.values ?? [];
    // Everything ticked is the same as no filter at all.
    const allValues = !tree && list.length > 0 && v.size === list.length && !p.data?.capped;
    const allDays = !!tree && !!d && d.size === tree.reduce((s, y) => s + y.days.length, 0) && v.size === list.length;
    const send = () => p.onPick(allValues || allDays ? [] : [...v], allDays || !tree || !d ? [] : compact(tree, d));
    window.clearTimeout(timer.current);
    if (p.live) timer.current = window.setTimeout(send, 250);
    else setDirty(true);
    return send;
  };
  const sendRef = useRef<() => void>(() => {});
  const change = (v: Set<string>, d: Set<string> | null) => {
    setValues(v);
    setDays(d);
    // Ticking days replaces a from-to range.
    setFrom('');
    setTo('');
    sendRef.current = emit(v, d);
  };

  const needle = find.toLowerCase();
  const list = p.data?.values ?? [];
  const shown = needle ? list.filter((v) => v[0].toLowerCase().includes(needle)) : list;
  const shownDays = tree ? tree.flatMap((y) => y.days).filter((d) => !needle || d.includes(needle)) : [];
  const total = shown.length + shownDays.length;
  const dayRows = new Map(p.data?.days ?? []);
  const totalRows = shown.reduce((s, v) => s + v[1], 0) + shownDays.reduce((s, d) => s + (dayRows.get(d) ?? 0), 0);
  const on = shown.filter((v) => values.has(v[0])).length + shownDays.filter((d) => days?.has(d)).length;
  const toggleAll = () => {
    const v = new Set(values);
    const d = new Set(days ?? []);
    for (const [x] of shown) on === total ? v.delete(x) : v.add(x);
    for (const x of shownDays) on === total ? d.delete(x) : d.add(x);
    change(v, tree ? d : days);
  };
  const toggleValue = (x: string) => {
    const v = new Set(values);
    if (!v.delete(x)) v.add(x);
    change(v, days);
  };
  const toggleNode = (n: Node, all: boolean) => {
    const d = new Set(days ?? []);
    for (const x of n.days) all ? d.delete(x) : d.add(x);
    change(values, d);
  };
  const flip = (id: string) => {
    const o = new Set(open);
    if (!o.delete(id)) o.add(id);
    setOpen(o);
  };

  const node = (n: Node, depth: number): JSX.Element | null => {
    if (needle && !n.days.some((d) => d.includes(needle))) return null;
    const picked = n.days.filter((d) => days?.has(d)).length;
    const state = picked === 0 ? 'off' : picked === n.days.length ? 'on' : 'some';
    const expanded = open.has(n.id) || (!!needle && n.kids.length > 0);
    return (
      <div key={n.id}>
        <div className="vrow" style={{ paddingLeft: 6 + depth * 16 }}>
          <span className={`twist${n.kids.length ? '' : ' none'}`} onClick={() => flip(n.id)}>
            {expanded ? '\u25BE' : '\u25B8'}
          </span>
          <label>
            <Tick state={state} onChange={() => toggleNode(n, state === 'on')} />
            <span className="vtext">{n.label}</span>
          </label>
          <span className="vcount">{count(n.rows)}</span>
        </div>
        {expanded && n.kids.map((k) => node(k, depth + 1))}
      </div>
    );
  };

  const applyText = () => p.onText(op, noValue(op) ? '' : value);

  return (
    <div className="popwrap" onMouseDown={(e) => e.target === e.currentTarget && p.onClose()} onKeyDown={(e) => e.key === 'Escape' && p.onClose()}>
      <div className="fpop" style={{ left: p.x, top: p.y }}>
        <div className="ptabs">
          <button className={tab === 'values' ? 'on' : ''} onClick={() => setTab('values')}>
            Values
          </button>
          <button className={tab === 'text' ? 'on' : ''} onClick={() => setTab('text')}>
            Text Filters
          </button>
          <span className="pcol" title={p.column}>
            {p.column}
          </span>
        </div>
        {tab === 'values' ? (
          <>
            <div className="vfind">
              <input autoFocus placeholder={'Enter text to search\u2026'} spellCheck={false} value={find} onChange={(e) => setFind(e.target.value)} />
            </div>
            {tree && p.data?.clock && (
              <div className="trange" onKeyDown={(e) => e.key === 'Enter' && applyRange()}>
                <label>
                  <span>From</span>
                  <input type="datetime-local" step={1} min={p.data.span?.[0]} max={p.data.span?.[1]} value={from} onChange={(e) => setFrom(e.target.value)} />
                </label>
                <label>
                  <span>To</span>
                  <input type="datetime-local" step={1} min={p.data.span?.[0]} max={p.data.span?.[1]} value={to} onChange={(e) => setTo(e.target.value)} />
                </label>
                <button className="primary" disabled={!from && !to} onClick={applyRange} title="Keep the rows between these two times (both included)">
                  Apply
                </button>
              </div>
            )}
            <div className="vlist">
              {p.data === null && <div className="dim vnote">Counting values{'\u2026'}</div>}
              {p.data?.capped && <div className="dim vnote">This column has more than 50,000 different values. Use Text Filters, or the filter row.</div>}
              {p.data !== null && total > 0 && (
                <label className="vrow all">
                  <Tick state={on === 0 ? 'off' : on === total ? 'on' : 'some'} onChange={toggleAll} />
                  <span className="vtext">{needle ? '(All found)' : '(All)'}</span>
                  <span className="vcount">{count(totalRows)}</span>
                </label>
              )}
              {tree?.map((y) => node(y, 0))}
              {shown.slice(0, 2000).map(([v, n]) => (
                <label key={v} className="vrow" title={v}>
                  <input type="checkbox" checked={values.has(v)} onChange={() => toggleValue(v)} />
                  <span className={`vtext${v ? '' : ' dim'}`}>{v || '(Blanks)'}</span>
                  <span className="vcount">{count(n)}</span>
                </label>
              ))}
              {shown.length > 2000 && <div className="dim vnote">Showing the 2,000 most frequent of {count(shown.length)}. Type above to narrow the list.</div>}
              {p.data !== null && total === 0 && !p.data.capped && <div className="dim vnote">Nothing matches.</div>}
            </div>
          </>
        ) : (
          <div className="ptext">
            <select value={op} onChange={(e) => setOp(e.target.value as Op)}>
              {OPS.map((o) => (
                <option key={o.id} value={o.id}>
                  {o.label}
                </option>
              ))}
            </select>
            <input
              autoFocus
              placeholder={op === 'date' ? '2026-01-31, 2026-12-30 12:00..2026-12-31 15:00' : 'Value'}
              spellCheck={false}
              disabled={noValue(op)}
              value={value}
              onChange={(e) => setValue(e.target.value)}
              onKeyDown={(e) => e.key === 'Enter' && applyText()}
            />
            <div className="dim vnote">Replaces the ticked values of this column. Enter applies.</div>
          </div>
        )}
        <div className="pfoot">
          <button
            onClick={() => {
              window.clearTimeout(timer.current);
              setValues(new Set());
              setDays(tree ? new Set() : null);
              setFrom('');
              setTo('');
              setValue('');
              setDirty(false);
              p.onClear();
            }}
          >
            Clear Filter
          </button>
          <span className="grow" />
          {tab === 'text' ? (
            <button className="primary" onClick={applyText}>
              Apply
            </button>
          ) : (
            !p.live && (
              <button
                className="primary"
                disabled={!dirty}
                onClick={() => {
                  sendRef.current();
                  setDirty(false);
                }}
              >
                Apply
              </button>
            )
          )}
          <button onClick={p.onClose}>Close</button>
        </div>
      </div>
    </div>
  );
}
