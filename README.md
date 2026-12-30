<p align="center"><img src="docs/logo.svg" width="96" alt="Chronicle Scope logo"></p>

# Chronicle Scope

For DFIR engineers. Excel's too clunky, Timeline Explorer's kinda slow.

This is like a clone of the classic Timeline Explorer, rewritten in Rust (Tauri + React) to be faster. It also has a JSON/XML formatter and several quality-of-life features.

![Filtering a time range](docs/filter.png)

## What it does

- Opens CSV and TSV files of 5 to 10 GB (UTF-8 or UTF-16) and scrolls them without loading them into memory.
- Find box that filters as you type, across all columns.
- Per-column filters: contains, equals, starts/ends with, greater/less than, regex, empty, and combinations with And / Or / Not.
- Excel-style header popup: tick the values you want, with row counts next to each.
- Time filters by year, month, day, or an exact range such as `2026-12-30 12:00..2026-12-31 15:00`.
- Sort by up to three columns, group by a column, tag rows, export what is on screen.
- Excel-like selection and copy, drag to reorder columns and tabs, six colour themes, Ctrl + wheel to zoom.
- Session (filters, column layout, tags) is restored when you reopen a file.

### Timestamps it understands

EZ Tools and Hayabusa output, ISO 8601, RFC 2822, US and European dates, month names (`Jan 31, 2026 1:02:03 PM`), compact ISO (`20260131T130203Z`), Unix time in seconds / milliseconds / microseconds / nanoseconds, Windows FILETIME and WebKit time. Columns that only hold dates still get the year / month / day tree; the time-of-day range is hidden for them.

### JSON / XML viewer

Double-click a cell (or press Enter) to read it formatted and coloured, with search inside the cell.

![Formatted JSON cell](docs/viewer.png)

## Why it is fast

- **No import step.** The app reads the original file directly. It only builds an index of where each row starts, in parallel, so a file is usable seconds after opening and nothing is written to disk.
- **Every core, every scan.** Filters and searches run over 16 MB blocks of the file in parallel.
- **Skip rows early.** Before a row is split into cells, the scanner looks for a literal string the filter requires in the raw bytes, and most rows are rejected there.
- **Search inside a result reads only that result.** Filter 40 million rows down to 36,000, and the next search reads those 36,000 rows.
- **Value lists are counted once.** After a file opens, every column is counted in one background pass, so header popups open instantly.
- **Canvas grid.** Only the rows on screen are drawn.

Measured on a 10 GB CSV with 40.6 million rows (file already in the OS cache, one desktop machine, not a formal benchmark):

| Operation | Time |
|---|---|
| Filter across the whole file | about 2 s |
| Search inside a filtered result (36,543 rows) | about 0.45 s |
| Count the values of every column (background) | about 3 s |
| Open a header popup afterwards | 1 to 3 ms |
| Peak memory during the above | about 0.8 GB |

Sorting a long text column over the whole file is the slow case: 11 to 16 s and several GB of memory.

## Download and run

Get `Chronicle-Scope.exe` from the [latest release](https://github.com/Estuaryyy/Chronicle-Scope/releases/latest).

Windows 10/11, 64-bit. The app is a single `.exe`; it needs the WebView2 Runtime, which ships with Windows 11 and current Windows 10.

Settings and sessions are stored in a `data` folder next to the exe. The app never writes next to your evidence files, opens them read-only, and makes no network connections.

The exe is not code-signed, so SmartScreen will warn on first run.

## Build from source

Requirements: Rust (stable, MSVC toolchain), Node.js 20+, Visual Studio Build Tools.

```
cd app
npm install
npx tauri build --no-bundle
```

The exe is written to `app/src-tauri/target/release/chronicle-scope.exe`.

Tests need a sample CSV with the columns produced by the generator in `engine-bench`:

```
cd engine-bench
cargo run --release -- gen sample.csv 0.3
cd ../app/src-tauri
set CS_TEST_CSV=..\..\engine-bench\sample.csv
cargo test --release
```

## Layout

- `app/src` - the interface (React, TypeScript, canvas grid).
- `app/src-tauri/src` - commands, filter compiler, sort, counts.
- `engine-bench/src/engine.rs` - the scan engine shared with the app, plus a command-line benchmark.

## Limitations

- Windows only.
- Group by is a one-level side panel; value lists stop at 50,000 distinct values.
- Export is CSV only.
- Time filters use the time as written in the cell; no time-zone conversion.

## License

MIT. See [LICENSE](LICENSE).
