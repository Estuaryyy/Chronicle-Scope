import { useEffect, useRef, useState } from 'react';
import { flushSync } from 'react-dom';
import { open as openDialog, save as saveDialog } from '@tauri-apps/plugin-dialog';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import { api, type SortSpec } from './api';
import { clean, columnLeaf, columnValues, emptyRoot, exprText, noValue, rootToUi, setColumnLeaf, setColumnValues, uiToRoot, type And, type Expr, type Op } from './filter';
import { Grid, type Highlight } from './Grid';
import { FilterEditor, GroupPanel } from './dialogs';
import { FilterPopup, type PopupData } from './popup';
import { CellViewer, migrate, SettingsDialog, type Settings } from './viewer';
import { moved, startReorder } from './reorder';

const GIB = 1024 ** 3;
const num = (n: number) => n.toLocaleString('en-US');

interface Tab {
  doc: number;
  path: string;
  name: string;
  size: number;
  columns: string[];
  preview: string[][];
  ready: boolean;
  totalRows: number;
  viewRows: number;
  version: number;
  root: And;
  /** Filter kept while the tick box under the grid is off. */
  enabled: boolean;
  /** Text of the Find box: rows without it are hidden, matches are highlighted. */
  global: string;
  tagged: boolean;
  sort: SortSpec[];
  /** Column the rows are grouped by, the group on screen, and the group list. */
  group: { col: number; value: string | null; list: [string, number][] | null; capped: boolean; key: string } | null;
  note: string;
  widths: number[];
  hidden: boolean[];
  /** Column indexes in display order. */
  order: number[];
  busy: boolean;
  lastMs: number | null;
  error: string | null;
  tagCount: number;
  selected: number | null;
  selRows: number;
  selCols: number;
}

function sizeText(n: number) {
  return n >= GIB ? `${(n / GIB).toFixed(2)} GB` : `${(n / 1024 ** 2).toFixed(1)} MB`;
}

/** The filter sent to the engine: the filter row and editor, plus the group on screen. */
function viewExpr(t: Tab, root: And = t.root, withGroup = true): Expr | null {
  const base = t.enabled ? clean(root) : null;
  const g = t.group;
  if (!withGroup || !g || g.value === null) return base;
  const leaf: Expr = g.value === '' ? { t: 'leaf', col: g.col, op: 'empty', value: '' } : { t: 'leaf', col: g.col, op: 'equals', value: g.value };
  return { t: 'and', items: base ? [base, leaf] : [leaf] };
}

function defaultWidths(columns: string[], preview: string[][]) {
  return columns.map((c, i) => {
    let len = c.length + 3;
    for (const r of preview.slice(0, 60)) len = Math.max(len, (r[i] ?? '').length);
    return Math.round(Math.min(420, Math.max(64, len * 6.8 + 26)));
  });
}

/** A saved column order is used only if it still names every column exactly once. */
function validOrder(order: unknown, n: number): number[] {
  const plain = Array.from({ length: n }, (_, i) => i);
  if (!Array.isArray(order) || order.length !== n) return plain;
  return [...order].sort((a, b) => a - b).every((v, i) => v === i) ? (order as number[]) : plain;
}

export function App() {
  const [tabs, setTabs] = useState<Tab[]>([]);
  const [active, setActive] = useState(-1);
  const [settings, setSettings] = useState<Settings>(() => migrate({ theme: localStorage.getItem('theme') ?? undefined }));
  const [menu, setMenu] = useState(false);
  const [recent, setRecent] = useState<string[]>([]);
  const [viewer, setViewer] = useState<{ title: string; text: string } | null>(null);
  const [editor, setEditor] = useState(false);
  const [prefs, setPrefs] = useState(false);
  const [picker, setPicker] = useState<{ doc: number; col: number; x: number; y: number; data: PopupData | null } | null>(null);
  const [progress, setProgress] = useState(0);
  const [bar, setBar] = useState<'idle' | 'run' | 'done'>('idle');
  const [notice, setNotice] = useState<string | null>(null);
  const tabsRef = useRef<Tab[]>([]);
  const activeRef = useRef(-1);
  const seq = useRef(new Map<number, number>());
  const timers = useRef(new Map<number, number>());
  const saved = useRef(new Map<number, string>());
  /** Which engine call of the running request is in flight, out of how many. */
  const phases = useRef(new Map<number, { i: number; n: number; quiet: boolean }>());
  const shown = useRef(0);
  const settingsLoaded = useRef(false);
  const searchRef = useRef<HTMLInputElement>(null);
  const tabsBox = useRef<HTMLDivElement>(null);
  activeRef.current = active;

  const get = (doc: number) => tabsRef.current.find((t) => t.doc === doc);
  const update = (doc: number, ch: Partial<Tab>) => {
    tabsRef.current = tabsRef.current.map((t) => (t.doc === doc ? { ...t, ...ch } : t));
    setTabs(tabsRef.current);
  };
  const tab = tabs.find((t) => t.doc === active);
  const say = (text: string) => {
    setNotice(text);
    setTimeout(() => setNotice((n) => (n === text ? null : n)), 5000);
  };

  useEffect(() => {
    document.documentElement.dataset.theme = settings.theme;
    localStorage.setItem('theme', settings.theme);
    if (settingsLoaded.current) api.saveSettings(JSON.stringify(settings)).catch(() => {});
  }, [settings]);

  // ------------------------------------------------------------ view

  const runView = async (doc: number) => {
    const t = get(doc);
    if (!t || !t.ready) return;
    const mine = (seq.current.get(doc) ?? 0) + 1;
    seq.current.set(doc, mine);
    update(doc, { busy: true, error: null });
    try {
      // Group counts cover every row the filter keeps, so they are taken
      // before the view is narrowed to the group on screen.
      const key = JSON.stringify([viewExpr(t, t.root, false), t.global, t.tagged]);
      const regroup = !!t.group && t.group.key !== key;
      const n = regroup ? 3 : 1;
      if (t.group && regroup) {
        const col = t.group.col;
        phases.current.set(doc, { i: 0, n, quiet: false });
        const base = await api.setView(doc, viewExpr(t, t.root, false), t.global, t.tagged, []);
        if (seq.current.get(doc) !== mine || base.cancelled) {
          if (seq.current.get(doc) === mine) update(doc, { busy: false });
          return;
        }
        phases.current.set(doc, { i: 1, n, quiet: true });
        const list = await api.columnValues(doc, col);
        if (seq.current.get(doc) !== mine) return;
        const g = get(doc)?.group;
        if (g && g.col === col) update(doc, { group: { ...g, list: list.capped ? [] : list.values, capped: list.capped, key } });
      }
      const now = get(doc) ?? t;
      // The engine's own counter still shows the previous call until the new one starts.
      phases.current.set(doc, { i: n - 1, n, quiet: true });
      const call = api.setView(doc, viewExpr(now), now.global, now.tagged, now.sort);
      window.setTimeout(() => seq.current.get(doc) === mine && phases.current.set(doc, { i: n - 1, n, quiet: false }), 90);
      const info = await call;
      if (seq.current.get(doc) !== mine || info.cancelled) {
        if (seq.current.get(doc) === mine) update(doc, { busy: false });
        return;
      }
      update(doc, { busy: false, viewRows: info.rows, version: (get(doc)?.version ?? 0) + 1, lastMs: info.ms, selected: null, selRows: 0, selCols: 0 });
    } catch (e) {
      if (seq.current.get(doc) === mine) update(doc, { busy: false, error: String(e) });
    }
  };

  /**
   * Applies now, or after a pause while typing. The filter row waits for Enter
   * on large files; the Find box (`find`) always applies after a pause.
   */
  const apply = (doc: number, commit: boolean, find = false) => {
    const t = get(doc);
    if (!t) return;
    window.clearTimeout(timers.current.get(doc));
    if (commit) runView(doc);
    else if (t.size < GIB) timers.current.set(doc, window.setTimeout(() => runView(doc), 280));
    // A search inside a small filtered result only reads those rows, so it can follow the typing.
    else if (find) timers.current.set(doc, window.setTimeout(() => runView(doc), t.enabled && clean(t.root) !== null && t.viewRows <= 2_000_000 ? 280 : 700));
  };

  // The bar is the share of the whole request that is done. It never moves
  // back, and it reaches the end at the moment the result is on screen.
  const anyBusy = tabs.some((t) => t.busy);
  useEffect(() => {
    if (!anyBusy) {
      // A bar that was on screen runs to the end and fades; one that never
      // appeared (the result came at once) stays hidden.
      setBar((b) => (b === 'run' ? 'done' : 'idle'));
      const id = window.setTimeout(() => setBar((b) => (b === 'done' ? 'idle' : b)), 700);
      return () => window.clearTimeout(id);
    }
    shown.current = 0;
    setProgress(0);
    // Results that arrive within 150 ms show no bar at all.
    const show = window.setTimeout(() => setBar('run'), 150);
    const id = window.setInterval(async () => {
      const t = tabsRef.current.find((x) => x.doc === activeRef.current && x.busy);
      if (!t) return;
      const ph = phases.current.get(t.doc) ?? { i: 0, n: 1, quiet: false };
      const part = ph.quiet ? 0 : await api.progress(t.doc).catch(() => 0);
      const value = (ph.i + part) / ph.n;
      const cap = Math.min((ph.i + 1) / ph.n, 0.985);
      // While the engine is busy with something it cannot count (ordering
      // keys in memory), the bar creeps instead of standing still.
      shown.current = Math.min(0.985, value > shown.current ? value : shown.current + Math.max(0, cap - shown.current) * 0.004);
      setProgress(shown.current);
    }, 60);
    return () => {
      window.clearTimeout(show);
      window.clearInterval(id);
    };
  }, [anyBusy]);

  // ------------------------------------------------------------ files

  const openPath = async (path: string) => {
    const already = tabsRef.current.find((t) => t.path.toLowerCase() === path.toLowerCase());
    if (already) return setActive(already.doc);
    try {
      const info = await api.open(path);
      let t: Tab = {
        doc: info.doc,
        path: info.path,
        name: info.name,
        size: info.size,
        columns: info.columns,
        preview: info.preview,
        ready: false,
        totalRows: 0,
        viewRows: 0,
        version: 0,
        root: emptyRoot(),
        enabled: true,
        global: '',
        tagged: false,
        sort: [],
        group: null,
        note: info.note,
        widths: defaultWidths(info.columns, info.preview),
        hidden: info.columns.map(() => false),
        order: info.columns.map((_, i) => i),
        busy: false,
        lastMs: null,
        error: null,
        tagCount: 0,
        selected: null,
        selRows: 0,
        selCols: 0,
      };
      let restored = false;
      if (info.session) {
        try {
          const s = JSON.parse(info.session);
          if (Array.isArray(s.widths) && s.widths.length === t.columns.length) {
            t = { ...t, widths: s.widths, hidden: s.hidden ?? t.hidden, order: validOrder(s.order, t.columns.length) };
          }
          const sort: SortSpec[] = Array.isArray(s.sort) ? s.sort : s.sort ? [s.sort] : [];
          const group = s.group && s.group.col < t.columns.length ? { col: s.group.col, value: s.group.value ?? null, list: null, capped: false, key: '' } : null;
          t = { ...t, root: s.root ?? t.root, enabled: s.enabled ?? true, global: s.global ?? '', tagged: !!s.tagged, sort, group };
          restored = !!(clean(t.root) || t.global || t.tagged || t.sort.length || t.group);
        } catch {
          /* an unreadable session is ignored */
        }
      }
      tabsRef.current = [...tabsRef.current, t];
      setTabs(tabsRef.current);
      setActive(t.doc);
      const rows = await api.waitIndex(t.doc);
      update(t.doc, { ready: true, totalRows: rows, viewRows: rows, version: 1, tagCount: await api.tagCount(t.doc) });
      if (restored) runView(t.doc);
    } catch (e) {
      say(String(e));
    }
  };

  const pickFiles = async () => {
    setMenu(false);
    const picked = await openDialog({ multiple: true, filters: [{ name: 'CSV and TSV', extensions: ['csv', 'tsv', 'tab', 'txt', 'log'] }, { name: 'All files', extensions: ['*'] }] });
    const list = picked === null ? [] : Array.isArray(picked) ? picked : [picked];
    for (const f of list) await openPath(f);
  };

  const closeTab = (doc: number) => {
    const i = tabsRef.current.findIndex((t) => t.doc === doc);
    saveNow(doc);
    api.close(doc);
    tabsRef.current = tabsRef.current.filter((t) => t.doc !== doc);
    setTabs(tabsRef.current);
    if (doc === activeRef.current) setActive(tabsRef.current[Math.min(i, tabsRef.current.length - 1)]?.doc ?? -1);
  };

  const exportRows = async () => {
    setMenu(false);
    if (!tab || !tab.ready) return;
    const path = await saveDialog({ defaultPath: tab.name.replace(/(\.[^.]+)?$/, '_filtered.csv'), filters: [{ name: 'CSV', extensions: ['csv'] }] });
    if (!path) return;
    try {
      say(`Exported ${num(await api.exportView(tab.doc, path))} rows to ${path}`);
    } catch (e) {
      say(String(e));
    }
  };

  // ------------------------------------------------------------ values and groups

  /** Opens the value list of a column: every value of the column, counted the first time and kept after that. */
  const openValues = async (doc: number, col: number, at?: { x: number; y: number }) => {
    const t = get(doc);
    if (!t || !t.ready) return;
    const x = Math.max(4, Math.min(at?.x ?? 200, window.innerWidth - 334));
    const y = Math.max(4, Math.min(at?.y ?? 120, window.innerHeight - 440));
    setPicker({ doc, col, x, y, data: null });
    try {
      const list = await api.columnValues(doc, col, true);
      setPicker((p) => (p && p.doc === doc && p.col === col ? { ...p, data: { values: list.capped ? [] : list.values, capped: list.capped, days: list.days, clock: list.clock, span: list.span } } : p));
    } catch (e) {
      setPicker(null);
      say(String(e));
    }
  };

  const setGroup = (doc: number, col: number | null) => {
    update(doc, { group: col === null ? null : { col, value: null, list: null, capped: false, key: '' } });
    apply(doc, true);
  };

  // ------------------------------------------------------------ session

  const sessionOf = (t: Tab) =>
    JSON.stringify({ root: t.root, enabled: t.enabled, global: t.global, tagged: t.tagged, sort: t.sort, group: t.group && { col: t.group.col, value: t.group.value }, widths: t.widths, hidden: t.hidden, order: t.order });
  const saveNow = (doc: number) => {
    const t = get(doc);
    if (!t || !t.ready) return;
    const s = sessionOf(t);
    if (saved.current.get(doc) === s + t.tagCount) return;
    saved.current.set(doc, s + t.tagCount);
    api.saveSession(doc, s).catch(() => {});
  };
  useEffect(() => {
    const id = window.setTimeout(() => tabsRef.current.forEach((t) => saveNow(t.doc)), 700);
    return () => window.clearTimeout(id);
  });

  // ------------------------------------------------------------ startup and shortcuts

  useEffect(() => {
    api
      .loadSettings()
      .then((json) => {
        if (json) setSettings(migrate(JSON.parse(json)));
      })
      .catch(() => {})
      .finally(() => {
        settingsLoaded.current = true;
      });
    api.recent().then(setRecent).catch(() => {});
    api
      .initialFile()
      .then((f) => {
        if (f) openPath(f);
      })
      .catch(() => {});
    const un = getCurrentWebview().onDragDropEvent((e) => {
      if (e.payload.type === 'drop') e.payload.paths.forEach((f) => openPath(f));
    });
    const key = (e: KeyboardEvent) => {
      const t = tabsRef.current.find((x) => x.doc === activeRef.current);
      if (e.ctrlKey && e.key.toLowerCase() === 'o') {
        e.preventDefault();
        pickFiles();
      } else if (e.ctrlKey && e.key.toLowerCase() === 'f') {
        e.preventDefault();
        searchRef.current?.focus();
        searchRef.current?.select();
      } else if (e.ctrlKey && e.key === ',') {
        e.preventDefault();
        setPrefs(true);
      } else if (e.ctrlKey && e.key.toLowerCase() === 'w' && t) {
        e.preventDefault();
        closeTab(t.doc);
      } else if (e.key === 'Escape' && t?.busy) {
        api.cancel(t.doc);
        seq.current.set(t.doc, (seq.current.get(t.doc) ?? 0) + 1);
        setBar('idle');
        update(t.doc, { busy: false });
      }
    };
    window.addEventListener('keydown', key);
    window.addEventListener('contextmenu', (e) => e.preventDefault());
    return () => {
      un.then((f) => f());
      window.removeEventListener('keydown', key);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    if (menu) api.recent().then(setRecent).catch(() => {});
  }, [menu]);

  // ------------------------------------------------------------ render

  const cleaned = tab ? clean(tab.root) : null;
  const highlights: Highlight[] = [];
  if (tab) {
    // Only the Find text is marked in the cells; filter values are not.
    if (tab.global) highlights.push({ col: null, term: tab.global.toLowerCase() });
  }
  const filtered = !!tab && tab.ready && tab.viewRows !== tab.totalRows;
  const pickerTab = picker ? tabs.find((t) => t.doc === picker.doc) : undefined;
  const setFind = (doc: number, text: string, commit: boolean) => {
    update(doc, { global: text });
    apply(doc, commit, true);
  };

  return (
    <div className="app">
      <div className="top">
        <div className="tabs" ref={tabsBox}>
          {tabs.map((t, i) => (
            <div
              key={t.doc}
              className={`tab${t.doc === active ? ' on' : ''}`}
              title={`${t.path}\n${sizeText(t.size)}`}
              onMouseDown={(e) => {
                setActive(t.doc);
                const els = [...(tabsBox.current?.querySelectorAll<HTMLElement>('.tab') ?? [])];
                startReorder(e, i, els, [], (from, to) =>
                  flushSync(() => {
                    tabsRef.current = moved(tabsRef.current, from, to);
                    setTabs(tabsRef.current);
                  }),
                );
              }}
            >
              <span>{t.name}</span>
              <button className="x" onMouseDown={(e) => e.stopPropagation()} onClick={() => closeTab(t.doc)}>
                {'\u00D7'}
              </button>
            </div>
          ))}
          <button className="plus" title="Open file (Ctrl+O)" onClick={pickFiles}>
            +
          </button>
        </div>
        <div className={`search${tab?.global ? ' on' : ''}`}>
          <input
            ref={searchRef}
            placeholder="Find in all columns"
            title="Shows only the rows that contain this text, on top of the filters"
            spellCheck={false}
            disabled={!tab}
            value={tab?.global ?? ''}
            onChange={(e) => tab && setFind(tab.doc, e.target.value, false)}
            onKeyDown={(e) => {
              if (!tab) return;
              if (e.key === 'Enter') apply(tab.doc, true);
              if (e.key === 'Escape' && tab.global) setFind(tab.doc, '', true);
            }}
          />
          {tab?.global ? (
            <button
              className="x"
              title="Clear the search (filters stay)"
              onClick={() => {
                setFind(tab.doc, '', true);
                searchRef.current?.focus();
              }}
            >
              {'\u00D7'}
            </button>
          ) : (
            <span className="hint">Ctrl+F</span>
          )}
        </div>
        <button className="menubtn" title="Menu" onClick={() => setMenu(!menu)}>
          {'\u2261'}
        </button>
      </div>

      {tab ? (
        <>
          <div className={`bar ${tab.busy && bar === 'run' ? 'run' : bar === 'done' ? 'done' : ''}`}>
            <div style={{ width: tab.busy && bar === 'run' ? `${Math.max(2, progress * 100)}%` : bar === 'done' ? '100%' : 0 }} />
          </div>
          <div className="mid">
            {tab.group && (
              <GroupPanel
                column={tab.columns[tab.group.col]}
                values={tab.group.list}
                capped={tab.group.capped}
                selected={tab.group.value}
                onPick={(value) => {
                  const g = get(tab.doc)?.group;
                  if (!g) return;
                  update(tab.doc, { group: { ...g, value } });
                  apply(tab.doc, true);
                }}
                onClose={() => setGroup(tab.doc, null)}
              />
            )}
            <Grid
              doc={tab.doc}
              version={tab.version}
              ready={tab.ready}
              columns={tab.columns}
              widths={tab.widths}
              hidden={tab.hidden}
              order={tab.order}
              rowCount={tab.viewRows}
              preview={tab.preview}
              root={tab.root}
              sort={tab.sort}
              highlights={highlights}
              theme={settings.theme}
              rowH={settings.rowH}
              fontPx={settings.fontPx}
              onSort={(col, additive, desc) => {
                const cur = get(tab.doc)!.sort;
                const at = cur.findIndex((s) => s.col === col);
                let next: SortSpec[];
                if (desc !== undefined && !additive) next = [{ col, desc }];
                else if (!additive) next = cur.length === 1 && at === 0 ? (cur[0].desc ? [] : [{ col, desc: true }]) : [{ col, desc: false }];
                else if (at < 0) next = [...cur, { col, desc: false }];
                // Shift+click on a sorted column: ascending, then descending, then out of the sort.
                else next = cur[at].desc ? cur.filter((_, i) => i !== at) : cur.map((s, i) => (i === at ? { col, desc: true } : s));
                if (next.length > 3) return say('Sorting uses at most three columns');
                update(tab.doc, { sort: next });
                apply(tab.doc, true);
              }}
              onHeader={(col, action, at) => {
                if (action === 'values') openValues(tab.doc, col, at);
                else if (action === 'group') setGroup(tab.doc, col);
                else update(tab.doc, { hidden: tab.hidden.map((h, i) => (i === col ? true : h)) });
              }}
              onOrder={(order) => update(tab.doc, { order })}
              onWidth={(col, w) => update(tab.doc, { widths: tab.widths.map((x, i) => (i === col ? w : x)) })}
              onFilter={(col, op, value, commit) => {
                const cur = get(tab.doc)!;
                update(tab.doc, { root: setColumnLeaf(cur.root, col, op, value), enabled: true });
                apply(tab.doc, commit || noValue(op));
              }}
              onQuickFilter={(col, op: Op, value) => {
                update(tab.doc, { root: setColumnLeaf(get(tab.doc)!.root, col, op, value.replace(/\u2026$/, '')), enabled: true });
                apply(tab.doc, true);
              }}
              onOpenCell={async (rowId, col) => {
                try {
                  setViewer({ title: `${tab.columns[col]} \u00B7 line ${num(rowId)}`, text: await api.fetchCell(tab.doc, rowId, col) });
                } catch (e) {
                  say(String(e));
                }
              }}
              onCopyCell={async (rowId, col) => {
                await navigator.clipboard.writeText(await api.fetchCell(tab.doc, rowId, col));
                say('Cell copied');
              }}
              onZoom={(step) =>
                setSettings((v) => {
                  const fontPx = Math.min(20, Math.max(10, v.fontPx + step));
                  return fontPx === v.fontPx ? v : { ...v, fontPx, rowH: Math.min(48, Math.max(fontPx + 8, v.rowH + step * 2)) };
                })
              }
              onCopyRange={async (start, count, cols) => {
                try {
                  await navigator.clipboard.writeText(await api.copyRows(tab.doc, start, count, cols, true));
                  say(`Copied ${num(count)} ${count === 1 ? 'row' : 'rows'} \u00D7 ${cols.length} ${cols.length === 1 ? 'column' : 'columns'}, with header`);
                } catch (e) {
                  say(String(e));
                }
              }}
              onTag={async (rowId) => {
                const [on, count] = await api.toggleTag(tab.doc, rowId);
                update(tab.doc, { tagCount: count });
                return on;
              }}
              onSelect={(rowId, rows, cols) => {
                const cur = get(tab.doc);
                if (cur && (cur.selected !== rowId || cur.selRows !== rows || cur.selCols !== cols)) update(tab.doc, { selected: rowId, selRows: rows, selCols: cols });
              }}
            />
          </div>
          <div className="fbar">
            <button
              className="x"
              title="Clear filter"
              disabled={!cleaned}
              onClick={() => {
                update(tab.doc, { root: emptyRoot(), enabled: true });
                apply(tab.doc, true);
              }}
            >
              {'\u00D7'}
            </button>
            <input
              type="checkbox"
              title="Filter on or off"
              disabled={!cleaned}
              checked={!!cleaned && tab.enabled}
              onChange={(e) => {
                update(tab.doc, { enabled: e.target.checked });
                apply(tab.doc, true);
              }}
            />
            <span className={`ftext${cleaned && tab.enabled ? '' : ' off'}`}>{cleaned ? exprText(cleaned, tab.columns) : 'No filter'}</span>
            <button onClick={() => setEditor(true)}>Edit filter</button>
          </div>
          <div className="status">
            <span>
              {tab.ready ? `${num(tab.totalRows)} rows` : 'Indexing rows\u2026'}
              {filtered && <b>{` \u00B7 ${num(tab.viewRows)} match`}</b>}
              {tab.selRows > 1 || tab.selCols > 1
                ? ` \u00B7 ${num(tab.selRows)} ${tab.selRows === 1 ? 'row' : 'rows'} \u00D7 ${tab.selCols} ${tab.selCols === 1 ? 'column' : 'columns'} selected`
                : tab.selected !== null && ` \u00B7 line ${num(tab.selected)} selected`}
              {` \u00B7 ${num(tab.tagCount)} tagged`}
              {tab.lastMs !== null && ` \u00B7 ${num(Math.round(tab.lastMs))} ms`}
              {` \u00B7 ${sizeText(tab.size)}`}
              {tab.note && ` \u00B7 ${tab.note}`}
            </span>
            <label title="Show only tagged rows">
              <input
                type="checkbox"
                checked={tab.tagged}
                onChange={(e) => {
                  update(tab.doc, { tagged: e.target.checked });
                  apply(tab.doc, true);
                }}
              />
              Tagged only
            </label>
            <span className="grow" />
            <span className={tab.error ? 'err' : ''}>
              {tab.error ?? notice ?? (tab.busy ? `Scanning ${Math.round(progress * 100)}% \u00B7 Esc to cancel` : tab.size >= GIB ? 'Press Enter to apply a filter' : 'Filters apply as you type')}
            </span>
          </div>
        </>
      ) : (
        <div className="empty">
          <div className="card">
            <h1>
              Chronicle <em>Scope</em>
            </h1>
            <p>Open a CSV file, or drop one on this window.</p>
            <button className="primary" onClick={pickFiles}>
              Open file
            </button>
            <span className="dim">Ctrl+O</span>
            {notice && <p className="err">{notice}</p>}
            {recent.length > 0 && (
              <div className="recent">
                <div className="dim">Recent</div>
                {recent.map((r) => (
                  <div key={r} className="ritem" title={r} onClick={() => openPath(r)}>
                    {r}
                  </div>
                ))}
              </div>
            )}
          </div>
        </div>
      )}

      {menu && (
        <div className="menu main" onMouseLeave={() => setMenu(false)}>
          <div className="mitem" onClick={pickFiles}>
            Open file<span className="key">Ctrl+O</span>
          </div>
          <div className={`mitem${tab?.ready ? '' : ' disabled'}`} onClick={exportRows}>
            Export rows on screen
          </div>
          <div
            className="mitem"
            onClick={() => {
              setPrefs(true);
              setMenu(false);
            }}
          >
            Settings{'\u2026'}
            <span className="key">Ctrl+,</span>
          </div>

          {tab && (
            <>
              <div className="msep">Columns</div>
              <div className="mscroll">
                {tab.order.map((i) => (
                  <label key={i} className="mitem">
                    <input type="checkbox" checked={!tab.hidden[i]} onChange={(e) => update(tab.doc, { hidden: tab.hidden.map((h, j) => (j === i ? !e.target.checked : h)) })} />
                    {tab.columns[i]}
                  </label>
                ))}
              </div>
            </>
          )}
          {recent.length > 0 && (
            <>
              <div className="msep">Recent files</div>
              {recent.slice(0, 8).map((r) => (
                <div
                  key={r}
                  className="mitem"
                  title={r}
                  onClick={() => {
                    setMenu(false);
                    openPath(r);
                  }}
                >
                  {r.split(/[\\/]/).pop()}
                </div>
              ))}
            </>
          )}
        </div>
      )}
      {viewer && <CellViewer title={viewer.title} text={viewer.text} onClose={() => setViewer(null)} />}
      {prefs && <SettingsDialog value={settings} onChange={setSettings} onClose={() => setPrefs(false)} />}
      {picker && pickerTab && (
        <FilterPopup
          key={`${picker.doc}:${picker.col}`}
          column={pickerTab.columns[picker.col]}
          x={picker.x}
          y={picker.y}
          data={picker.data}
          picked={columnValues(pickerTab.root, picker.col)}
          text={{ op: columnLeaf(pickerTab.root, picker.col)?.op ?? 'contains', value: columnLeaf(pickerTab.root, picker.col)?.value ?? '' }}
          live={pickerTab.size < GIB}
          onClose={() => setPicker(null)}
          onPick={(values, dates) => {
            update(picker.doc, { root: setColumnValues(get(picker.doc)!.root, picker.col, values, dates), enabled: true });
            apply(picker.doc, true);
          }}
          onText={(op, value) => {
            update(picker.doc, { root: setColumnLeaf(setColumnValues(get(picker.doc)!.root, picker.col, []), picker.col, op, value), enabled: true });
            apply(picker.doc, true);
          }}
          onClear={() => {
            update(picker.doc, { root: setColumnValues(get(picker.doc)!.root, picker.col, []), enabled: true });
            apply(picker.doc, true);
          }}
        />
      )}
      {editor && tab && (
        <FilterEditor
          initial={rootToUi(tab.root)}
          columns={tab.columns}
          onClose={() => setEditor(false)}
          onApply={(g) => {
            update(tab.doc, { root: uiToRoot(g), enabled: true });
            setEditor(false);
            apply(tab.doc, true);
          }}
        />
      )}
    </div>
  );
}
