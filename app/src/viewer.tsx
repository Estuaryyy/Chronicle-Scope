import { useEffect, useMemo, useRef, useState } from 'react';
import type { ReactNode } from 'react';

// ---------------------------------------------------------------- formatting

/** A run of text and its colour class ('' for plain text). */
type Tok = [text: string, cls: string];

const MAX_FORMAT = 4 << 20;

/**
 * Lays JSON out one field per line and classifies every piece. It is lenient
 * on purpose: logs often carry JSON with unescaped backslashes (Windows
 * paths), which a strict parser rejects. Only the bracket structure has to
 * hold; anything else is shown as it is. Returns null when it does not.
 */
function formatJson(src: string): Tok[] | null {
  const out: Tok[] = [];
  const n = src.length;
  const stack: string[] = [];
  let i = 0;
  const ws = (k: number) => {
    while (k < n && (src[k] === ' ' || src[k] === '\n' || src[k] === '\r' || src[k] === '\t')) k++;
    return k;
  };
  const nl = () => out.push(['\n' + '  '.repeat(stack.length), '']);
  while (i < n) {
    i = ws(i);
    if (i >= n) break;
    const ch = src[i];
    if (ch === '"') {
      let j = i + 1;
      while (j < n && src[j] !== '"') j += src[j] === '\\' && (src[j + 1] === '"' || src[j + 1] === '\\') ? 2 : 1;
      if (j >= n) return null;
      const isKey = stack[stack.length - 1] === '{' && src[ws(j + 1)] === ':';
      out.push([src.slice(i, j + 1), isKey ? 'j-key' : 'j-str']);
      i = j + 1;
    } else if (ch === '{' || ch === '[') {
      const close = ws(i + 1);
      if (src[close] === (ch === '{' ? '}' : ']')) {
        out.push([ch + src[close], 'j-p']);
        i = close + 1;
      } else {
        out.push([ch, 'j-p']);
        stack.push(ch);
        nl();
        i++;
      }
    } else if (ch === '}' || ch === ']') {
      if (stack.pop() !== (ch === '}' ? '{' : '[')) return null;
      nl();
      out.push([ch, 'j-p']);
      i++;
    } else if (ch === ',') {
      out.push([',', 'j-p']);
      nl();
      i++;
    } else if (ch === ':') {
      out.push([': ', 'j-p']);
      i++;
    } else {
      let j = i;
      while (j < n && !',}]:\n\r\t '.includes(src[j])) j++;
      const word = src.slice(i, j);
      out.push([word, /^-?\d/.test(word) ? 'j-num' : /^(true|false|null)$/i.test(word) ? 'j-lit' : '']);
      i = Math.max(j, i + 1);
    }
  }
  return stack.length === 0 && out.length > 1 ? out : null;
}

/** Splits one tag such as `<Data Name="x">` into name, attributes and values. */
function tagTokens(tag: string, out: Tok[]) {
  if (/^<(!--|\?|!)/.test(tag)) {
    out.push([tag, 'x-com']);
    return;
  }
  const m = /^(<\/?)([^\s/>]+)([\s\S]*?)(\/?>)$/.exec(tag);
  if (!m) {
    out.push([tag, '']);
    return;
  }
  out.push([m[1], 'j-p'], [m[2], 'x-tag']);
  const re = /([^\s=]+)(\s*=\s*)("[^"]*"|'[^']*'|[^\s]+)|(\s+)|([^\s]+)/g;
  for (let a = re.exec(m[3]); a; a = re.exec(m[3])) {
    if (a[1]) out.push([a[1], 'j-key'], [a[2], 'j-p'], [a[3], 'j-str']);
    else out.push([a[0], '']);
  }
  out.push([m[4], 'j-p']);
}

/** One element per line, indented by depth, with tags and attributes classified. */
function formatXml(src: string): Tok[] {
  const out: Tok[] = [];
  let depth = 0;
  for (const line of src.replace(/>\s*</g, '>\n<').split('\n')) {
    const closing = /^<\//.test(line);
    const selfContained = /^<[^!?/][^>]*>.*<\/[^>]+>$/.test(line) || /\/>$/.test(line) || /^<[!?]/.test(line);
    if (closing) depth = Math.max(0, depth - 1);
    out.push([(out.length ? '\n' : '') + '  '.repeat(depth), '']);
    for (const part of line.split(/(<[^>]*>)/)) {
      if (!part) continue;
      if (part.startsWith('<') && part.endsWith('>')) tagTokens(part, out);
      else out.push([part, 'x-text']);
    }
    if (!closing && !selfContained && /^<[^/]/.test(line)) depth++;
  }
  return out;
}

/** `Name: value` and `name=value` lines of plain log text get their names coloured. */
function formatText(src: string): Tok[] {
  const out: Tok[] = [];
  for (const line of src.split('\n')) {
    if (out.length) out.push(['\n', '']);
    const m = /^(\s*[\w .()/-]{1,40}?)(\s*[:=]\s)(.*)$/.exec(line);
    if (m) out.push([m[1], 'j-key'], [m[2], 'j-p'], [m[3], '']);
    else out.push([line, '']);
  }
  return out;
}

function pretty(text: string): { kind: string; toks: Tok[] } {
  const t = text.trim();
  if (text.length <= MAX_FORMAT) {
    if (t.startsWith('{') || t.startsWith('[')) {
      const toks = formatJson(t);
      if (toks) return { kind: 'JSON', toks };
    }
    if (t.startsWith('<') && t.endsWith('>')) return { kind: 'XML', toks: formatXml(t) };
    if (/^\s*[\w .()/-]{1,40}?\s*[:=]\s/m.test(text)) return { kind: 'Text', toks: formatText(text) };
  }
  return { kind: 'Text', toks: [[text, '']] };
}

/** Coloured text with the matches of `needle` marked. Content is always plain text. */
function render(toks: Tok[], needle: string, current: number): { nodes: ReactNode[]; count: number } {
  const hits: number[] = [];
  const n = needle.toLowerCase();
  if (n) {
    const low = toks.map((t) => t[0]).join('').toLowerCase();
    for (let k = low.indexOf(n); k >= 0 && hits.length < 5000; k = low.indexOf(n, k + n.length)) hits.push(k);
  }
  const nodes: ReactNode[] = [];
  let at = 0;
  let h = 0;
  let key = 0;
  for (const [text, cls] of toks) {
    const end = at + text.length;
    let pos = at;
    const parts: ReactNode[] = [];
    while (pos < end) {
      while (h < hits.length && hits[h] + n.length <= pos) h++;
      const start = h < hits.length ? hits[h] : Infinity;
      if (start > pos) {
        const stop = Math.min(end, start);
        parts.push(text.slice(pos - at, stop - at));
        pos = stop;
      } else {
        const stop = Math.min(end, start + n.length);
        parts.push(
          <mark key={key++} className={h === current ? 'cur' : undefined} data-hit={h}>
            {text.slice(pos - at, stop - at)}
          </mark>,
        );
        pos = stop;
      }
    }
    nodes.push(
      cls ? (
        <span key={key++} className={cls}>
          {parts}
        </span>
      ) : (
        parts
      ),
    );
    at = end;
  }
  return { nodes, count: hits.length };
}

// ---------------------------------------------------------------- cell viewer

export function CellViewer(p: { title: string; text: string; onClose(): void }) {
  const fmt = useMemo(() => pretty(p.text), [p.text]);
  const [raw, setRaw] = useState(false);
  const [wrap, setWrap] = useState(true);
  const [find, setFind] = useState('');
  const [cur, setCur] = useState(0);
  const [copied, setCopied] = useState(false);
  const findRef = useRef<HTMLInputElement>(null);
  const preRef = useRef<HTMLPreElement>(null);
  const toks = useMemo<Tok[]>(() => (raw ? [[p.text, '']] : fmt.toks), [raw, p.text, fmt]);
  const { nodes, count } = useMemo(() => render(toks, find, cur), [toks, find, cur]);

  useEffect(() => {
    preRef.current?.querySelector(`mark[data-hit="${cur}"]`)?.scrollIntoView({ block: 'center' });
  }, [cur, find, toks]);

  return (
    <div
      className="overlay"
      onMouseDown={(e) => e.target === e.currentTarget && p.onClose()}
      onKeyDown={(e) => {
        if (e.key === 'Escape') p.onClose();
        if (e.key.toLowerCase() === 'f' && e.ctrlKey) {
          e.preventDefault();
          e.stopPropagation();
          findRef.current?.focus();
          findRef.current?.select();
        }
      }}
    >
      <div className="dialog viewer" tabIndex={-1} ref={(el) => el && !el.contains(document.activeElement) && el.focus()}>
        <div className="dtitle">
          <span>{p.title}</span>
          <button className="x" onClick={p.onClose}>
            {'\u00D7'}
          </button>
        </div>
        <div className="dbar">
          <div className="seg">
            <button className={raw ? '' : 'on'} onClick={() => setRaw(false)}>
              Formatted
            </button>
            <button className={raw ? 'on' : ''} onClick={() => setRaw(true)}>
              Raw
            </button>
          </div>
          <input
            ref={findRef}
            className="find"
            placeholder="Find in cell   Ctrl+F"
            value={find}
            spellCheck={false}
            onChange={(e) => {
              setFind(e.target.value);
              setCur(0);
            }}
            onKeyDown={(e) => {
              if (e.key === 'Enter' && count) setCur((cur + (e.shiftKey ? count - 1 : 1)) % count);
              if (e.key === 'Escape' && find) {
                e.stopPropagation();
                setFind('');
              }
            }}
          />
          <span className="dim">{find ? (count ? `${cur + 1} / ${count}` : 'no match') : ''}</span>
          <span className="grow" />
          <button className={wrap ? 'on' : ''} onClick={() => setWrap(!wrap)}>
            Wrap
          </button>
          <button
            onClick={() => {
              navigator.clipboard.writeText(toks.map((t) => t[0]).join('')).then(() => {
                setCopied(true);
                setTimeout(() => setCopied(false), 1200);
              });
            }}
          >
            {copied ? 'Copied' : 'Copy'}
          </button>
        </div>
        <pre ref={preRef} className={wrap ? 'wrap' : ''}>
          {nodes}
        </pre>
        <div className="dfoot">
          <span>
            {p.text.length.toLocaleString('en-US')} characters {'\u00B7'} {fmt.kind === 'Text' ? 'plain text' : `${fmt.kind} detected`}
          </span>
          <span>Esc to close</span>
        </div>
      </div>
    </div>
  );
}

// ---------------------------------------------------------------- settings

export type ThemeId = 'cadmium' | 'graphite' | 'ulysses' | 'dark' | 'material' | 'onedark';

export interface Settings {
  theme: ThemeId;
  /** Font size and row height of the grid cells, in pixels. */
  fontPx: number;
  rowH: number;
}

export const DEFAULT_SETTINGS: Settings = { theme: 'onedark', fontPx: 12, rowH: 26 };

/** The six themes of MarkText: background, accent and heading colour of each. */
export const THEMES: { id: ThemeId; label: string; dark: boolean; swatch: [string, string, string] }[] = [
  { id: 'cadmium', label: 'Cadmium Light', dark: false, swatch: ['#ffffff', '#21b56f', '#3b7fc4'] },
  { id: 'graphite', label: 'Graphite Light', dark: false, swatch: ['#f7f7f7', '#6886aa', '#a0522d'] },
  { id: 'ulysses', label: 'Ulysses Light', dark: false, swatch: ['#f3f3f3', '#0c8bba', '#c0478c'] },
  { id: 'dark', label: 'Dark', dark: true, swatch: ['#282828', '#f48237', '#7fb4e0'] },
  { id: 'material', label: 'Material Dark', dark: true, swatch: ['#34393f', '#f48237', '#80cbc4'] },
  { id: 'onedark', label: 'One Dark', dark: true, swatch: ['#282c34', '#e2c08d', '#61afef'] },
];

/** Settings from disk, whatever version wrote them. */
export function migrate(raw: Record<string, unknown>): Settings {
  const out = { ...DEFAULT_SETTINGS };
  const old: Record<string, ThemeId> = { 'light:one': 'cadmium', 'light:material': 'graphite', 'light:ulysses': 'ulysses', 'dark:one': 'onedark', 'dark:material': 'material', 'dark:ulysses': 'dark' };
  const theme = String(raw.theme ?? '');
  if (THEMES.some((t) => t.id === theme)) out.theme = theme as ThemeId;
  else if (theme === 'light' || theme === 'dark') out.theme = old[`${theme}:${String(raw.palette ?? 'one')}`] ?? out.theme;
  if (typeof raw.fontPx === 'number') out.fontPx = Math.min(20, Math.max(10, raw.fontPx));
  if (typeof raw.rowH === 'number') out.rowH = Math.min(48, Math.max(out.fontPx + 8, raw.rowH));
  return out;
}

export function SettingsDialog(p: { value: Settings; onChange(s: Settings): void; onClose(): void }) {
  const v = p.value;
  const set = (ch: Partial<Settings>) => p.onChange({ ...v, ...ch });
  return (
    <div className="overlay" onMouseDown={(e) => e.target === e.currentTarget && p.onClose()} onKeyDown={(e) => e.key === 'Escape' && p.onClose()}>
      <div className="dialog settings" tabIndex={-1} ref={(el) => el && !el.contains(document.activeElement) && el.focus()}>
        <div className="dtitle">
          <span>Settings</span>
          <button className="x" onClick={p.onClose}>
            {'\u00D7'}
          </button>
        </div>
        <div className="sbody">
          <div className="shead">Theme</div>
          <div className="themes">
            {THEMES.map((t) => (
              <button key={t.id} className={`theme${v.theme === t.id ? ' on' : ''}`} onClick={() => set({ theme: t.id })}>
                <span className="tprev" style={{ background: t.swatch[0], color: t.dark ? '#d8d8d8' : '#333' }}>
                  <b style={{ color: t.swatch[2] }}>Column</b>
                  <i style={{ background: t.swatch[1] }} />
                  <span>row of text</span>
                </span>
                {t.label}
              </button>
            ))}
          </div>
          <div className="shead">Grid</div>
          <div className="srow">
            <span>Text size</span>
            <input type="range" min={10} max={20} step={1} value={v.fontPx} onChange={(e) => set({ fontPx: +e.target.value, rowH: Math.max(v.rowH, +e.target.value + 8) })} />
            <span className="sval">{v.fontPx} px</span>
          </div>
          <div className="srow">
            <span>Row height</span>
            <input type="range" min={18} max={48} step={1} value={v.rowH} onChange={(e) => set({ rowH: Math.max(+e.target.value, v.fontPx + 8) })} />
            <span className="sval">{v.rowH} px</span>
          </div>
          <div className="dim snote">Changes apply at once and are saved in the data folder next to the program.</div>
        </div>
        <div className="dfoot">
          <span />
          <span className="btns">
            <button onClick={() => p.onChange({ ...DEFAULT_SETTINGS, theme: v.theme })}>Reset sizes</button>
            <button className="primary" onClick={p.onClose}>
              Done
            </button>
          </span>
        </div>
      </div>
    </div>
  );
}