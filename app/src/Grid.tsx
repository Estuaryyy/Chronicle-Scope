import type React from 'react';
import { useCallback, useEffect, useRef, useState } from 'react';
import { flushSync } from 'react-dom';
import { api, type Row, type SortSpec } from './api';
import { columnFiltered, columnLeaf, noValue, opInfo, OPS, type And, type Op } from './filter';
import { moved, startReorder } from './reorder';

const PIN_TAG = 36;
const SB = 12;
const PAGE = 200;

export interface Highlight {
  col: number | null;
  term: string;
}

export interface GridProps {
  doc: number;
  version: number;
  ready: boolean;
  columns: string[];
  widths: number[];
  hidden: boolean[];
  /** Column indexes in display order. */
  order: number[];
  rowCount: number;
  preview: string[][];
  root: And;
  sort: SortSpec[];
  highlights: Highlight[];
  theme: string;
  /** Row height and font size of the cells, in pixels. */
  rowH: number;
  fontPx: number;
  onSort(col: number, additive: boolean, desc?: boolean): void;
  /** t is where a filter popup should open (under the header). */
  onHeader(col: number, action: 'values' | 'group' | 'hide', at?: { x: number; y: number }): void;
  onOrder(order: number[]): void;
  onWidth(col: number, width: number): void;
  onFilter(col: number, op: Op, value: string, commit: boolean): void;
  onOpenCell(rowId: number, col: number): void;
  onCopyCell(rowId: number, col: number): void;
  /** Copies rows `start..start+count` of the view, the given columns only. */
  onCopyRange(start: number, count: number, cols: number[]): void;
  onQuickFilter(col: number, op: Op, value: string): void;
  onTag(rowId: number): Promise<boolean>;
  onSelect(rowId: number | null, rows: number, cols: number): void;
  /** Ctrl + wheel over the grid: +1 larger, -1 smaller. */
  onZoom(step: number): void;
}

interface Cell {
  r: number;
  c: number;
}

/** Scroll position of each open file, kept while the user is on another tab. */
const scrollMemo = new Map<number, { top: number; left: number }>();

export function Grid(p: GridProps) {
  const wrapRef = useRef<HTMLDivElement>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const colsRef = useRef<HTMLDivElement>(null);
  const filtersRef = useRef<HTMLDivElement>(null);
  const vThumb = useRef<HTMLDivElement>(null);
  const hThumb = useRef<HTMLDivElement>(null);
  const [left, setLeft] = useState(0);
  const [opMenu, setOpMenu] = useState<{ col: number; x: number; y: number } | null>(null);
  const [hdrMenu, setHdrMenu] = useState<{ col: number; x: number; y: number } | null>(null);
  const [ctxMenu, setCtxMenu] = useState<{ x: number; y: number; rowId: number; col: number; value: string } | null>(null);
  const pr = useRef(p);
  pr.current = p;
  const s = useRef({
    doc: -1,
    version: -1,
    top: 0,
    left: 0,
    /** Selection: from `anchor` to `sel` (the current cell); `rows` means whole rows. */
    sel: null as Cell | null,
    anchor: null as Cell | null,
    rows: false,
    hover: -1,
    cache: new Map<number, Row[]>(),
    pending: new Set<number>(),
    gen: 0,
    raf: 0,
    charW: 6.6,
    rowsFit: 1,
    maxTop: 0,
    maxLeft: 0,
  }).current;

  const ROW = p.rowH;
  const PIN_NUM = Math.round(60 + p.fontPx * 3);
  const PIN = PIN_NUM + PIN_TAG;
  const FONT = `${p.fontPx}px Consolas, "Cascadia Mono", "Courier New", monospace`;
  const pad = Math.round(p.fontPx / 2);

  const visible = () => pr.current.order.filter((i) => !pr.current.hidden[i]);
  const rowTotal = () => (pr.current.ready ? pr.current.rowCount : pr.current.preview.length);

  /** The selected block: rows r0..r1, and positions c0..c1 in the visible columns. */
  const block = (vis: number[]) => {
    if (!s.sel) return null;
    const a = s.anchor ?? s.sel;
    const pa = Math.max(0, vis.indexOf(a.c));
    const pf = Math.max(0, vis.indexOf(s.sel.c));
    return {
      r0: Math.min(a.r, s.sel.r),
      r1: Math.max(a.r, s.sel.r),
      c0: s.rows ? 0 : Math.min(pa, pf),
      c1: s.rows ? vis.length - 1 : Math.max(pa, pf),
    };
  };

  const getRow = (ri: number): Row | undefined => {
    const q = pr.current;
    if (!q.ready) {
      const cells = q.preview[ri];
      return cells ? { id: ri + 1, tagged: false, cells } : undefined;
    }
    const page = Math.floor(ri / PAGE);
    const rows = s.cache.get(page);
    if (rows) return rows[ri - page * PAGE];
    if (!s.pending.has(page)) {
      s.pending.add(page);
      const gen = s.gen;
      api
        .fetchRows(q.doc, page * PAGE, PAGE)
        .then((got) => {
          if (gen !== s.gen) return;
          s.pending.delete(page);
          s.cache.set(page, got);
          if (s.cache.size > 80) {
            const here = Math.floor(s.top / PAGE);
            for (const k of [...s.cache.keys()]) if (Math.abs(k - here) > 30) s.cache.delete(k);
          }
          schedule();
        })
        .catch(() => s.pending.delete(page));
    }
    return undefined;
  };

  const draw = () => {
    const q = pr.current;
    const c = canvasRef.current;
    if (!c) return;
    const W = c.clientWidth;
    const H = c.clientHeight;
    if (!W || !H) return;
    const dpr = window.devicePixelRatio || 1;
    if (c.width !== Math.round(W * dpr) || c.height !== Math.round(H * dpr)) {
      c.width = Math.round(W * dpr);
      c.height = Math.round(H * dpr);
    }
    const ctx = c.getContext('2d')!;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    const cs = getComputedStyle(c);
    const color = (n: string) => cs.getPropertyValue(n).trim();
    const bg = color('--bg');
    const alt = color('--alt');
    const hoverBg = color('--hover');
    const fg = color('--text');
    const muted = color('--muted');
    const line = color('--line');
    const accent = color('--accent');
    const selBg = color('--sel');
    const hl = color('--hl');
    const tag = color('--tag');
    ctx.font = FONT;
    ctx.textBaseline = 'middle';
    s.charW = ctx.measureText('0000000000').width / 10;

    const vis = visible();
    const total = vis.reduce((a, i) => a + q.widths[i], 0);
    const rowCount = rowTotal();
    s.rowsFit = Math.max(1, Math.floor((H - SB) / ROW));
    s.maxTop = Math.max(0, rowCount - s.rowsFit);
    s.maxLeft = Math.max(0, total - (W - PIN - SB));
    s.top = Math.min(Math.max(0, s.top), s.maxTop);
    if (s.left > s.maxLeft) {
      s.left = s.maxLeft;
      setLeft(s.left);
    }
    const b = block(vis);

    ctx.fillStyle = bg;
    ctx.fillRect(0, 0, W, H);
    const first = Math.floor(s.top);
    const off = -(s.top - first) * ROW;
    const n = Math.ceil(H / ROW) + 1;
    const shown: { y: number; ri: number; row?: Row; picked: boolean }[] = [];
    for (let i = 0; i < n; i++) {
      const ri = first + i;
      if (ri >= rowCount) break;
      shown.push({ y: off + i * ROW, ri, row: getRow(ri), picked: !!b && ri >= b.r0 && ri <= b.r1 });
    }

    for (const { y, ri, row, picked } of shown) {
      if (ri % 2) {
        ctx.fillStyle = alt;
        ctx.fillRect(0, y, W, ROW);
      }
      if (ri === s.hover && !picked) {
        ctx.fillStyle = hoverBg;
        ctx.fillRect(0, y, W, ROW);
      }
      if (picked && s.rows) {
        ctx.fillStyle = selBg;
        ctx.fillRect(0, y, W, ROW);
      }
      if (row) {
        let x = PIN - s.left;
        vis.forEach((ci, pos) => {
          const w = q.widths[ci];
          if (x + w > PIN && x < W) {
            if (picked && !s.rows && b && pos >= b.c0 && pos <= b.c1) {
              ctx.fillStyle = selBg;
              ctx.fillRect(x, y, w, ROW);
            }
            const max = Math.max(0, Math.floor((w - pad * 2) / s.charW));
            let text = (row.cells[ci] ?? '').replace(/[\r\n\t]+/g, ' ');
            if (text.length > max) text = text.slice(0, Math.max(0, max - 1)) + '\u2026';
            if (q.highlights.length) {
              const low = text.toLowerCase();
              ctx.fillStyle = hl;
              for (const h of q.highlights) {
                if (h.col !== null && h.col !== ci) continue;
                let k = low.indexOf(h.term);
                while (k >= 0) {
                  ctx.fillRect(x + pad + k * s.charW, y + 3, h.term.length * s.charW, ROW - 6);
                  k = low.indexOf(h.term, k + h.term.length);
                }
              }
            }
            ctx.fillStyle = fg;
            if (/[^\x00-\x7f]/.test(text)) {
              ctx.save();
              ctx.beginPath();
              ctx.rect(x, y, w - 4, ROW);
              ctx.clip();
              ctx.fillText(text, x + pad, y + ROW / 2 + 0.5);
              ctx.restore();
            } else {
              ctx.fillText(text, x + pad, y + ROW / 2 + 0.5);
            }
            if (s.sel && s.sel.r === ri && s.sel.c === ci) {
              ctx.strokeStyle = accent;
              ctx.lineWidth = 1.5;
              ctx.strokeRect(x + 0.5, y + 0.5, w - 2, ROW - 2);
            }
          }
          x += w;
        });
      }
      ctx.fillStyle = line;
      ctx.fillRect(0, y + ROW - 1, W, 1);
    }
    ctx.fillStyle = line;
    let x = PIN - s.left;
    for (const ci of vis) {
      x += q.widths[ci];
      if (x > PIN && x < W) ctx.fillRect(x - 1, 0, 1, H);
    }

    // Pinned line-number and tag columns, drawn over the scrolled cells.
    ctx.fillStyle = bg;
    ctx.fillRect(0, 0, PIN, H);
    for (const { y, ri, row, picked } of shown) {
      if (ri % 2) {
        ctx.fillStyle = alt;
        ctx.fillRect(0, y, PIN, ROW);
      }
      if (ri === s.hover && !picked) {
        ctx.fillStyle = hoverBg;
        ctx.fillRect(0, y, PIN, ROW);
      }
      if (picked) {
        ctx.fillStyle = selBg;
        ctx.fillRect(0, y, PIN, ROW);
        if (s.rows) {
          ctx.fillStyle = accent;
          ctx.fillRect(0, y, 3, ROW - 1);
        }
      }
      if (row) {
        ctx.fillStyle = picked ? accent : muted;
        ctx.textAlign = 'right';
        ctx.fillText(row.id.toLocaleString('en-US'), PIN_NUM - 8, y + ROW / 2 + 0.5);
        ctx.textAlign = 'left';
        if (row.tagged) {
          ctx.fillStyle = tag;
          ctx.beginPath();
          ctx.roundRect(PIN_NUM + PIN_TAG / 2 - 5, y + ROW / 2 - 5, 10, 10, 2);
          ctx.fill();
        }
      }
      ctx.fillStyle = line;
      ctx.fillRect(0, y + ROW - 1, PIN, 1);
    }
    ctx.fillStyle = line;
    ctx.fillRect(PIN_NUM - 1, 0, 1, H);
    ctx.fillRect(PIN - 1, 0, 1, H);

    const vt = vThumb.current;
    if (vt) {
      const track = H - SB;
      const size = Math.max(28, (track * s.rowsFit) / Math.max(rowCount, 1));
      vt.style.display = s.maxTop > 0 ? 'block' : 'none';
      vt.style.height = `${size}px`;
      vt.style.top = `${s.maxTop ? ((track - size) * s.top) / s.maxTop : 0}px`;
    }
    const ht = hThumb.current;
    if (ht) {
      const track = W - PIN - SB;
      const size = Math.max(28, (track * track) / Math.max(total, 1));
      ht.style.display = s.maxLeft > 0 ? 'block' : 'none';
      ht.style.width = `${size}px`;
      ht.style.left = `${s.maxLeft ? ((track - size) * s.left) / s.maxLeft : 0}px`;
    }
  };
  const drawRef = useRef(draw);
  drawRef.current = draw;

  const schedule = useCallback(() => {
    if (!s.raf)
      s.raf = requestAnimationFrame(() => {
        s.raf = 0;
        drawRef.current();
      });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const scrollTo = (top: number, newLeft: number) => {
    s.top = Math.min(Math.max(0, top), s.maxTop);
    const l = Math.min(Math.max(0, newLeft), s.maxLeft);
    if (l !== s.left) {
      s.left = l;
      setLeft(l);
    }
    scrollMemo.set(pr.current.doc, { top: s.top, left: s.left });
    schedule();
  };
  const scrollRef = useRef(scrollTo);
  scrollRef.current = scrollTo;

  // A different file, or a new filter or sort result: drop cached rows.
  if (s.doc !== p.doc || s.version !== p.version) {
    const sameDoc = s.doc === p.doc;
    s.gen++;
    s.cache.clear();
    s.pending.clear();
    if (sameDoc) {
      s.top = 0;
    } else {
      const m = scrollMemo.get(p.doc);
      s.top = m?.top ?? 0;
      s.left = m?.left ?? 0;
    }
    s.sel = null;
    s.anchor = null;
    s.rows = false;
    s.doc = p.doc;
    s.version = p.version;
  }
  useEffect(() => {
    setLeft(s.left);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [p.doc]);
  useEffect(schedule);

  useEffect(() => {
    const c = canvasRef.current!;
    const ro = new ResizeObserver(schedule);
    ro.observe(c);
    const wheel = (e: WheelEvent) => {
      e.preventDefault();
      if (e.ctrlKey) {
        if (e.deltaY) pr.current.onZoom(e.deltaY < 0 ? 1 : -1);
        return;
      }
      const row = pr.current.rowH;
      const unit = e.deltaMode === 1 ? row : 1;
      if (e.shiftKey) scrollRef.current(s.top, s.left + (e.deltaY || e.deltaX) * unit);
      else scrollRef.current(s.top + (e.deltaY * unit) / row, s.left + e.deltaX * unit);
    };
    c.addEventListener('wheel', wheel, { passive: false });
    return () => {
      ro.disconnect();
      c.removeEventListener('wheel', wheel);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /** The row and column under the pointer. With `clamp`, the nearest one when outside. */
  const hit = (e: { clientX: number; clientY: number }, clamp = false) => {
    const r = canvasRef.current!.getBoundingClientRect();
    const x = e.clientX - r.left;
    const y = e.clientY - r.top;
    const count = rowTotal();
    let ri = Math.floor(s.top + y / ROW);
    if (clamp) {
      const last = Math.floor(s.top) + s.rowsFit;
      ri = Math.min(Math.max(ri, Math.floor(s.top) - 1, 0), last, count - 1);
    } else if (ri < 0 || ri >= count || x > r.width - SB || y > r.height - SB) return null;
    if (count === 0) return null;
    const vis = visible();
    if (x < PIN_NUM && !clamp) return { ri, zone: 'num' as const, col: -1 };
    if (x < PIN && !clamp) return { ri, zone: 'tag' as const, col: -1 };
    let cx = PIN - s.left;
    for (const ci of vis) {
      cx += pr.current.widths[ci];
      if (x < cx) return { ri, zone: 'cell' as const, col: ci };
    }
    return clamp && vis.length ? { ri, zone: 'cell' as const, col: vis[vis.length - 1] } : { ri, zone: 'num' as const, col: -1 };
  };

  const report = () => {
    const vis = visible();
    const b = block(vis);
    const row = s.sel ? getRow(s.sel.r) : undefined;
    pr.current.onSelect(row ? row.id : null, b ? b.r1 - b.r0 + 1 : 0, b ? b.c1 - b.c0 + 1 : 0);
  };

  /** Moves the current cell. `extend` keeps the anchor, so the block grows. */
  const select = (r: number, c: number, extend = false, rows = s.rows && extend) => {
    s.sel = { r, c };
    if (!extend || !s.anchor) s.anchor = { r, c };
    s.rows = rows;
    if (r < s.top) s.top = r;
    if (r >= Math.floor(s.top) + s.rowsFit) s.top = r - s.rowsFit + 1;
    report();
    schedule();
  };

  const copySelection = (wholeRows = false) => {
    const q = pr.current;
    const vis = visible();
    const b = block(vis);
    if (!b || !q.ready) return;
    const row = getRow(b.r0);
    if (!wholeRows && !s.rows && b.r0 === b.r1 && b.c0 === b.c1) {
      if (row) q.onCopyCell(row.id, vis[b.c0]);
    } else {
      q.onCopyRange(b.r0, b.r1 - b.r0 + 1, wholeRows || s.rows ? vis : vis.slice(b.c0, b.c1 + 1));
    }
  };

  const onMouseDown = (e: React.MouseEvent) => {
    wrapRef.current?.focus();
    setCtxMenu(null);
    setOpMenu(null);
    setHdrMenu(null);
    if (e.button !== 0) return;
    const h = hit(e);
    if (!h) return;
    const row = getRow(h.ri);
    if (h.zone === 'tag') {
      if (row && pr.current.ready)
        pr.current.onTag(row.id).then((on) => {
          row.tagged = on;
          schedule();
        });
      select(h.ri, s.sel?.c ?? visible()[0] ?? 0);
      return;
    }
    const byRow = h.zone === 'num';
    const col = byRow ? s.sel?.c ?? visible()[0] ?? 0 : h.col;
    select(h.ri, col, e.shiftKey, byRow || (e.shiftKey && s.rows));
    // Drag to grow the block; near the top or bottom edge the grid scrolls along.
    e.preventDefault();
    let last: { clientX: number; clientY: number } = e;
    const extend = () => {
      const m = hit(last, true);
      if (m) select(m.ri, byRow ? col : m.col, true, byRow);
    };
    const onMove = (m: MouseEvent) => {
      last = m;
      extend();
    };
    const timer = window.setInterval(() => {
      const r = canvasRef.current?.getBoundingClientRect();
      if (r && (last.clientY < r.top || last.clientY > r.bottom - SB)) extend();
    }, 40);
    const onUp = () => {
      window.clearInterval(timer);
      window.removeEventListener('mousemove', onMove);
      window.removeEventListener('mouseup', onUp);
    };
    window.addEventListener('mousemove', onMove);
    window.addEventListener('mouseup', onUp);
  };

  const onHover = (e: React.MouseEvent | null) => {
    const ri = e ? hit(e)?.ri ?? -1 : -1;
    if (ri !== s.hover) {
      s.hover = ri;
      schedule();
    }
  };

  const onDoubleClick = (e: React.MouseEvent) => {
    const h = hit(e);
    const row = h && getRow(h.ri);
    if (h && row && h.zone === 'cell' && pr.current.ready) pr.current.onOpenCell(row.id, h.col);
  };

  const onContextMenu = (e: React.MouseEvent) => {
    e.preventDefault();
    const h = hit(e);
    const row = h && getRow(h.ri);
    if (!h || !row || h.zone !== 'cell') return;
    const vis = visible();
    const b = block(vis);
    const pos = vis.indexOf(h.col);
    // A right-click inside the selected block keeps it, so it can be copied.
    if (!(b && h.ri >= b.r0 && h.ri <= b.r1 && pos >= b.c0 && pos <= b.c1)) select(h.ri, h.col);
    setCtxMenu({ x: Math.min(e.clientX, window.innerWidth - 250), y: Math.min(e.clientY, window.innerHeight - 200), rowId: row.id, col: h.col, value: row.cells[h.col] ?? '' });
  };

  const onKeyDown = (e: React.KeyboardEvent) => {
    if ((e.target as HTMLElement).tagName === 'INPUT') return;
    const q = pr.current;
    const count = rowTotal();
    const vis = visible();
    if (!count || !vis.length) return;
    const cur = s.sel ?? { r: Math.floor(s.top), c: vis[0] };
    const ci = Math.max(0, vis.indexOf(cur.c));
    const row = getRow(cur.r);
    const go = (r: number, c: number) => {
      e.preventDefault();
      select(Math.min(Math.max(0, r), count - 1), vis[Math.min(Math.max(0, c), vis.length - 1)], e.shiftKey);
    };
    const key = e.key.toLowerCase();
    if (e.key === 'ArrowDown') go(cur.r + 1, ci);
    else if (e.key === 'ArrowUp') go(cur.r - 1, ci);
    else if (e.key === 'ArrowRight') go(cur.r, ci + 1);
    else if (e.key === 'ArrowLeft') go(cur.r, ci - 1);
    else if (e.key === 'PageDown') go(cur.r + s.rowsFit, ci);
    else if (e.key === 'PageUp') go(cur.r - s.rowsFit, ci);
    else if (e.key === 'Home') go(e.ctrlKey ? 0 : cur.r, e.ctrlKey ? ci : 0);
    else if (e.key === 'End') go(e.ctrlKey ? count - 1 : cur.r, e.ctrlKey ? ci : vis.length - 1);
    else if (e.key === 'Enter' && row && q.ready) q.onOpenCell(row.id, cur.c);
    else if (key === 'c' && e.ctrlKey) {
      e.preventDefault();
      copySelection(e.shiftKey);
    } else if (key === 'a' && e.ctrlKey) {
      e.preventDefault();
      s.anchor = { r: 0, c: vis[0] };
      s.sel = { r: count - 1, c: cur.c };
      s.rows = true;
      report();
      schedule();
    } else if (e.key === ' ' && e.shiftKey) {
      e.preventDefault();
      select(cur.r, cur.c, false, true);
    } else if (e.key === ' ' && row && q.ready) {
      e.preventDefault();
      q.onTag(row.id).then((on) => {
        row.tagged = on;
        schedule();
      });
    }
  };

  const drag = (e: React.MouseEvent, move: (dx: number, dy: number) => void) => {
    e.preventDefault();
    e.stopPropagation();
    const x0 = e.clientX;
    const y0 = e.clientY;
    const onMove = (m: MouseEvent) => move(m.clientX - x0, m.clientY - y0);
    const onUp = () => {
      window.removeEventListener('mousemove', onMove);
      window.removeEventListener('mouseup', onUp);
    };
    window.addEventListener('mousemove', onMove);
    window.addEventListener('mouseup', onUp);
  };

  const dragV = (e: React.MouseEvent) => {
    const start = s.top;
    const track = canvasRef.current!.clientHeight - SB - vThumb.current!.offsetHeight;
    drag(e, (_dx, dy) => scrollTo(start + (track > 0 ? (dy / track) * s.maxTop : 0), s.left));
  };
  const dragH = (e: React.MouseEvent) => {
    const start = s.left;
    const track = canvasRef.current!.clientWidth - PIN - SB - hThumb.current!.offsetWidth;
    drag(e, (dx) => scrollTo(s.top, start + (track > 0 ? (dx / track) * s.maxLeft : 0)));
  };
  const pageV = (e: React.MouseEvent) => {
    if (e.target !== e.currentTarget) return;
    const below = e.clientY > vThumb.current!.getBoundingClientRect().top;
    scrollTo(s.top + (below ? s.rowsFit : -s.rowsFit), s.left);
  };

  const vis = p.order.filter((i) => !p.hidden[i]);

  /** Puts column `col` at position `to` among the visible columns. */
  const moveColumn = (col: number, to: number) => {
    const now = visible();
    const next = moved(now, now.indexOf(col), to);
    // Hidden columns keep their place relative to the visible one before them.
    const out: number[] = [];
    let k = 0;
    for (const c of pr.current.order) out.push(pr.current.hidden[c] ? c : next[k++]);
    flushSync(() => pr.current.onOrder(out));
    schedule();
  };

  const dragHeader = (e: React.MouseEvent, pos: number) => {
    if ((e.target as HTMLElement).closest('.rz, .hmenu, .hfilter')) return;
    const heads = [...(colsRef.current?.querySelectorAll<HTMLElement>('.hcell') ?? [])];
    const cells = [...(filtersRef.current?.querySelectorAll<HTMLElement>('.fcell') ?? [])];
    const col = vis[pos];
    startReorder(e, pos, heads, [cells], (_from, to) => moveColumn(col, to), {
      box: colsRef.current!,
      get: () => s.left,
      by: (dx) => scrollRef.current(s.top, s.left + dx),
    }, { height: () => (wrapRef.current?.getBoundingClientRect().bottom ?? 0) - (colsRef.current?.getBoundingClientRect().top ?? 0) - SB });
  };

  const headH = Math.max(26, ROW + 2);
  const menuItems = (items: [string, () => void][], close: () => void) =>
    items.map(([label, run]) => (
      <div
        key={label}
        className="mitem"
        onClick={() => {
          run();
          close();
        }}
      >
        {label}
      </div>
    ));

  return (
    <div className="grid" ref={wrapRef} tabIndex={0} onKeyDown={onKeyDown} style={{ fontSize: p.fontPx + 0.5 }}>
      <div className="ghead" style={{ height: headH }}>
        <div className="pin hcell num" style={{ width: PIN_NUM }}>#</div>
        <div className="pin hcell tagh" style={{ width: PIN_TAG }}>Tag</div>
        <div className="cols" ref={colsRef}>
          <div className="inner" style={{ left: -left }}>
            {vis.map((ci, pos) => {
              const filtered = columnFiltered(p.root, ci);
              const active = p.sort.some((x) => x.col === ci) || filtered;
              return (
                <div
                  key={ci}
                  className={`hcell${active ? ' act' : ''}`}
                  style={{ width: p.widths[ci] }}
                  title={`${p.columns[ci]}\nClick to sort, Shift+click to add to the sort, drag to move, right-click for the column menu`}
                  onMouseDown={(e) => dragHeader(e, pos)}
                  onClick={(e) => p.onSort(ci, e.shiftKey)}
                  onContextMenu={(e) => {
                    e.preventDefault();
                    setHdrMenu({ col: ci, x: Math.min(e.clientX, window.innerWidth - 230), y: e.clientY });
                  }}
                >
                  <span className="hname">{p.columns[ci]}</span>
                  {p.sort.map(
                    (x, si) =>
                      x.col === ci && (
                        <span key={si} className="arrow">
                          {x.desc ? '\u25BC' : '\u25B2'}
                          {p.sort.length > 1 ? si + 1 : ''}
                        </span>
                      ),
                  )}
                  <span
                    className={`hfilter${filtered ? ' on' : ''}`}
                    title="Filter this column by its values"
                    onClick={(e) => {
                      e.stopPropagation();
                      const r = e.currentTarget.closest('.hcell')!.getBoundingClientRect();
                      p.onHeader(ci, 'values', { x: r.left, y: r.bottom + 1 });
                    }}
                  >
                    <svg viewBox="0 0 12 12" width="11" height="11">
                      <path d="M1 1.5h10L7.2 6.3v4.2L4.8 9.3v-3z" fill="currentColor" />
                    </svg>
                  </span>
                  <span
                    className="hmenu"
                    title="Column menu"
                    onClick={(e) => {
                      e.stopPropagation();
                      const r = e.currentTarget.getBoundingClientRect();
                      setHdrMenu({ col: ci, x: Math.min(r.left, window.innerWidth - 230), y: r.bottom + 2 });
                    }}
                  >
                    {'\u25BE'}
                  </span>
                  <span
                    className="rz"
                    onClick={(e) => e.stopPropagation()}
                    onMouseDown={(e) => {
                      const w0 = p.widths[ci];
                      drag(e, (dx) => pr.current.onWidth(ci, Math.max(40, w0 + dx)));
                    }}
                  />
                </div>
              );
            })}
          </div>
        </div>
      </div>
      <div className="gfilter" style={{ height: headH + 1 }}>
        <div className="pin" style={{ width: PIN }} />
        <div className="cols" ref={filtersRef}>
          <div className="inner" style={{ left: -left }}>
            {vis.map((ci) => {
              const leaf = columnLeaf(p.root, ci);
              return (
                <FilterCell
                  key={`${p.doc}:${ci}`}
                  width={p.widths[ci]}
                  op={leaf?.op ?? 'contains'}
                  value={leaf?.value ?? ''}
                  onChange={(op, value, commit) => p.onFilter(ci, op, value, commit)}
                  onOpMenu={(x, y) => setOpMenu({ col: ci, x, y })}
                />
              );
            })}
          </div>
        </div>
      </div>
      <div className="gbody">
        <canvas ref={canvasRef} onMouseDown={onMouseDown} onMouseMove={onHover} onMouseLeave={() => onHover(null)} onDoubleClick={onDoubleClick} onContextMenu={onContextMenu} />
        <div className="vtrack" onMouseDown={pageV}>
          <div className="thumb" ref={vThumb} onMouseDown={dragV} />
        </div>
        <div className="htrack" style={{ left: PIN }}>
          <div className="thumb" ref={hThumb} onMouseDown={dragH} />
        </div>
      </div>
      {hdrMenu && (
        <div className="menu" style={{ left: hdrMenu.x, top: hdrMenu.y }} onMouseLeave={() => setHdrMenu(null)}>
          {(
            [
              ['Add to sort', 'M4 3v10M4 3 1.8 5.4M4 3l2.2 2.4M9 5h5.5M9 8.5h4M9 12h2.5', '', () => p.onSort(hdrMenu.col, true)],
              ['Filter by values\u2026', 'M2 3h12L9.6 8.4v4.2L6.4 11V8.4z', '', () => p.onHeader(hdrMenu.col, 'values', { x: hdrMenu.x, y: hdrMenu.y })],
              ['Group by this column', 'M2 3.5h5M5 7.5h9M5 11.5h9M2.5 5.5v6h1.5M2.5 7.5H4', '', () => p.onHeader(hdrMenu.col, 'group')],
              ['Hide column', 'M2 8s2.2-4 6-4 6 4 6 4-2.2 4-6 4-6-4-6-4zM8 6.3a1.7 1.7 0 1 0 0 3.4 1.7 1.7 0 0 0 0-3.4zM3 13 13 3', ' soft-danger', () => p.onHeader(hdrMenu.col, 'hide')],
            ] as [string, string, string, () => void][]
          ).map(([label, icon, cls, run]) => (
            <div
              key={label}
              className={`mitem${cls}`}
              onClick={() => {
                run();
                setHdrMenu(null);
              }}
            >
              <svg className="micon" viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round">
                <path d={icon} />
              </svg>
              {label}
            </div>
          ))}
        </div>
      )}
      {opMenu && (
        <div className="menu" style={{ left: opMenu.x, top: opMenu.y }} onMouseLeave={() => setOpMenu(null)}>
          {OPS.map((o) => (
            <div
              key={o.id}
              className="mitem"
              onClick={() => {
                const leaf = columnLeaf(p.root, opMenu.col);
                p.onFilter(opMenu.col, o.id, noValue(o.id) ? '' : leaf?.value ?? '', true);
                setOpMenu(null);
              }}
            >
              <span className="msym">{o.sym}</span>
              {o.label}
            </div>
          ))}
        </div>
      )}
      {ctxMenu && (
        <div className="menu" style={{ left: ctxMenu.x, top: ctxMenu.y }} onMouseLeave={() => setCtxMenu(null)}>
          {menuItems(
            [
              ['Copy selection', () => copySelection()],
              ['Copy whole rows', () => copySelection(true)],
              ['View cell', () => p.onOpenCell(ctxMenu.rowId, ctxMenu.col)],
              ['Filter: equals this value', () => p.onQuickFilter(ctxMenu.col, 'equals', ctxMenu.value)],
              ['Filter: does not equal this value', () => p.onQuickFilter(ctxMenu.col, 'notequals', ctxMenu.value)],
              ['Filter: contains this value', () => p.onQuickFilter(ctxMenu.col, 'contains', ctxMenu.value)],
            ],
            () => setCtxMenu(null),
          )}
        </div>
      )}
    </div>
  );
}

function FilterCell(p: {
  width: number;
  op: Op;
  value: string;
  onChange(op: Op, value: string, commit: boolean): void;
  onOpMenu(x: number, y: number): void;
}) {
  const [v, setV] = useState(p.value);
  useEffect(() => setV(p.value), [p.value]);
  const active = p.value !== '' || noValue(p.op);
  return (
    <div className={`fcell${active ? ' on' : ''}`} style={{ width: p.width }}>
      <button
        className="op"
        title={opInfo(p.op).label}
        onClick={(e) => {
          const r = e.currentTarget.getBoundingClientRect();
          p.onOpMenu(r.left, r.bottom + 1);
        }}
      >
        {opInfo(p.op).sym}
      </button>
      <input
        value={v}
        spellCheck={false}
        disabled={noValue(p.op)}
        onChange={(e) => {
          setV(e.target.value);
          p.onChange(p.op, e.target.value, false);
        }}
        onKeyDown={(e) => {
          if (e.key === 'Enter') p.onChange(p.op, v, true);
          if (e.key === 'Escape' && v) {
            setV('');
            p.onChange(p.op, '', true);
          }
        }}
      />
    </div>
  );
}
