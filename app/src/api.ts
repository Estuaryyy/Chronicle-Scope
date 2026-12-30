import { invoke } from '@tauri-apps/api/core';
import type { Expr } from './filter';

export interface OpenInfo {
  doc: number;
  path: string;
  name: string;
  size: number;
  columns: string[];
  preview: string[][];
  session: string | null;
  note: string;
}

export interface ValueList {
  values: [string, number][];
  capped: boolean;
  /** For a timestamp column: rows per day (`YYYY-MM-DD`), in date order. */
  days: [string, number][] | null;
  /** The timestamps give a time of day. */
  clock: boolean;
  /** Earliest and latest timestamp, as `YYYY-MM-DDThh:mm:ss`. */
  span: [string, string] | null;
  ms: number;
}

export interface Row {
  id: number;
  tagged: boolean;
  cells: string[];
}

export interface ViewInfo {
  rows: number;
  ms: number;
  cancelled: boolean;
}

export interface SortSpec {
  col: number;
  desc: boolean;
}

export const api = {
  open: (path: string) => invoke<OpenInfo>('open_file', { path }),
  waitIndex: (doc: number) => invoke<number>('wait_index', { doc }),
  fetchRows: (doc: number, start: number, count: number) => invoke<Row[]>('fetch_rows', { doc, start, count }),
  fetchCell: (doc: number, rowId: number, col: number) => invoke<string>('fetch_cell', { doc, rowId, col }),
  setView: (doc: number, expr: Expr | null, global: string, tagged: boolean, sort: SortSpec[]) =>
    invoke<ViewInfo>('set_view', { doc, expr, global, tagged, sort }),
  /** `all`: the whole column (counted once, then kept); otherwise the rows on screen. */
  columnValues: (doc: number, col: number, all = false) => invoke<ValueList>('column_values', { doc, col, all }),
  cancel: (doc: number) => invoke<void>('cancel', { doc }),
  progress: (doc: number) => invoke<number>('progress', { doc }),
  copyRows: (doc: number, start: number, count: number, cols: number[], header: boolean) => invoke<string>('copy_rows', { doc, start, count, cols, header }),
  loadSettings: () => invoke<string | null>('load_settings'),
  saveSettings: (json: string) => invoke<void>('save_settings', { json }),
  toggleTag: (doc: number, rowId: number) => invoke<[boolean, number]>('toggle_tag', { doc, rowId }),
  tagCount: (doc: number) => invoke<number>('tag_count', { doc }),
  saveSession: (doc: number, ui: string) => invoke<void>('save_session', { doc, ui }),
  exportView: (doc: number, path: string) => invoke<number>('export_view', { doc, path }),
  close: (doc: number) => invoke<void>('close_doc', { doc }),
  recent: () => invoke<string[]>('recent_files'),
  initialFile: () => invoke<string | null>('initial_file'),
};
