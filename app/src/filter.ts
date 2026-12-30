export type Op =
  | 'contains'
  | 'notcontains'
  | 'equals'
  | 'notequals'
  | 'starts'
  | 'ends'
  | 'gt'
  | 'ge'
  | 'lt'
  | 'le'
  | 'regex'
  | 'date'
  | 'empty'
  | 'notempty';

export interface Leaf {
  t: 'leaf';
  col: number | null;
  op: Op;
  value: string;
}
export interface And {
  t: 'and';
  items: Expr[];
}
export type Expr = And | { t: 'or'; items: Expr[] } | { t: 'not'; item: Expr } | Leaf;

export const OPS: { id: Op; sym: string; label: string; text: string }[] = [
  { id: 'contains', sym: '~', label: 'Contains', text: 'Contains' },
  { id: 'notcontains', sym: '!~', label: 'Does not contain', text: 'Not Contains' },
  { id: 'equals', sym: '=', label: 'Equals', text: '=' },
  { id: 'notequals', sym: '\u2260', label: 'Does not equal', text: '<>' },
  { id: 'starts', sym: '^', label: 'Begins with', text: 'Starts with' },
  { id: 'ends', sym: '$', label: 'Ends with', text: 'Ends with' },
  { id: 'gt', sym: '>', label: 'Is greater than', text: '>' },
  { id: 'ge', sym: '\u2265', label: 'Is greater than or equal to', text: '>=' },
  { id: 'lt', sym: '<', label: 'Is less than', text: '<' },
  { id: 'le', sym: '\u2264', label: 'Is less than or equal to', text: '<=' },
  { id: 'regex', sym: '.*', label: 'Matches regex', text: 'Matches' },
  { id: 'date', sym: '@', label: 'Is on date or time (2026-01, 31/01/2026, 2026-01-31 15:30, first..last)', text: 'On' },
  { id: 'empty', sym: '\u2205', label: 'Is blank', text: 'Is blank' },
  { id: 'notempty', sym: '!\u2205', label: 'Is not blank', text: 'Is not blank' },
];

export const opInfo = (op: Op) => OPS.find((o) => o.id === op) ?? OPS[0];
export const noValue = (op: Op) => op === 'empty' || op === 'notempty';
export const emptyRoot = (): And => ({ t: 'and', items: [] });

/** Drops conditions with no value and groups left empty. Null when nothing remains. */
export function clean(e: Expr): Expr | null {
  if (e.t === 'leaf') return e.value !== '' || noValue(e.op) ? e : null;
  if (e.t === 'not') {
    const inner = clean(e.item);
    return inner ? { t: 'not', item: inner } : null;
  }
  const items = e.items.map(clean).filter((x): x is Expr => x !== null);
  return items.length ? { t: e.t, items } : null;
}

/** The filter row edits the first top-level condition of each column. */
export function columnLeaf(root: And, col: number): Leaf | null {
  return (root.items.find((i) => i.t === 'leaf' && i.col === col) as Leaf | undefined) ?? null;
}

export function setColumnLeaf(root: And, col: number, op: Op, value: string): And {
  const at = root.items.findIndex((i) => i.t === 'leaf' && i.col === col);
  const leaf: Leaf = { t: 'leaf', col, op, value };
  const items = root.items.slice();
  if (at >= 0) items[at] = leaf;
  else items.push(leaf);
  return { t: 'and', items };
}

/** True for the conditions a value list owns: one column's leaf, or an Or of its picked values and dates. */
function ownedBy(e: Expr, col: number): boolean {
  if (e.t === 'leaf') return e.col === col;
  return e.t === 'or' && e.items.length > 0 && e.items.every((i) => i.t === 'leaf' && i.col === col && (i.op === 'equals' || i.op === 'empty' || i.op === 'date'));
}

/** True when any top-level condition restricts this column. */
export function columnFiltered(root: And, col: number): boolean {
  return root.items.some((e) => ownedBy(e, col) && clean(e) !== null);
}

/** What a column is restricted to by its value list: exact values ('' is blank) and dates. */
export function columnValues(root: And, col: number): { values: string[]; dates: string[] } {
  const values: string[] = [];
  const dates: string[] = [];
  for (const e of root.items) {
    if (!ownedBy(e, col)) continue;
    for (const l of e.t === 'leaf' ? [e] : (e as { items: Leaf[] }).items) {
      if (l.op === 'equals') values.push(l.value);
      if (l.op === 'empty') values.push('');
      if (l.op === 'date') dates.push(l.value);
    }
  }
  return { values, dates };
}

/** Restricts a column to the given values and dates (none removes every condition on it). */
export function setColumnValues(root: And, col: number, values: string[], dates: string[] = []): And {
  const items = root.items.filter((e) => !ownedBy(e, col));
  const leaves: Leaf[] = [
    ...values.map((v): Leaf => (v === '' ? { t: 'leaf', col, op: 'empty', value: '' } : { t: 'leaf', col, op: 'equals', value: v })),
    ...dates.map((v): Leaf => ({ t: 'leaf', col, op: 'date', value: v })),
  ];
  if (leaves.length === 1) items.push(leaves[0]);
  else if (leaves.length > 1) items.push({ t: 'or', items: leaves });
  return { t: 'and', items };
}

/** The filter written out the way Timeline Explorer shows it under the grid. */
export function exprText(e: Expr, columns: string[], top = true): string {
  if (e.t === 'leaf') {
    const name = e.col === null ? 'Any column' : columns[e.col] ?? `#${e.col}`;
    const o = opInfo(e.op);
    return noValue(e.op) ? `[${name}] ${o.text}` : `[${name}] ${o.text} '${e.value.replace(/'/g, "''")}'`;
  }
  if (e.t === 'not') return `Not ${exprText(e.item, columns, false)}`;
  const parts = e.items.map((i) => exprText(i, columns, false));
  const joined = parts.join(e.t === 'and' ? ' And ' : ' Or ');
  return top || parts.length < 2 ? joined : `(${joined})`;
}

// ---- the shape the filter editor works on

export interface UiCond {
  kind: 'cond';
  col: number | null;
  op: Op;
  value: string;
}
export interface UiGroup {
  kind: 'and' | 'or';
  not: boolean;
  items: (UiGroup | UiCond)[];
}

export function toUi(e: Expr): UiGroup | UiCond {
  if (e.t === 'leaf') return { kind: 'cond', col: e.col, op: e.op, value: e.value };
  if (e.t === 'not') {
    const u = toUi(e.item);
    return u.kind === 'cond' ? { kind: 'and', not: true, items: [u] } : { ...u, not: !u.not };
  }
  return { kind: e.t, not: false, items: e.items.map(toUi) };
}

export function fromUi(u: UiGroup | UiCond): Expr {
  if (u.kind === 'cond') return { t: 'leaf', col: u.col, op: u.op, value: u.value };
  const g: Expr = { t: u.kind, items: u.items.map(fromUi) };
  return u.not ? { t: 'not', item: g } : g;
}

/** Root of the editor for a stored filter, and back. */
export function rootToUi(root: And): UiGroup {
  if (root.items.length === 1 && root.items[0].t !== 'leaf') {
    const u = toUi(root.items[0]);
    if (u.kind !== 'cond') return u;
  }
  return toUi(root) as UiGroup;
}

export function uiToRoot(u: UiGroup): And {
  const e = fromUi(u);
  return e.t === 'and' ? e : { t: 'and', items: [e] };
}
