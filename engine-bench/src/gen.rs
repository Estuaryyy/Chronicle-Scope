//! Synthetic test file shaped like EvtxECmd output: CRLF line ends, quoted
//! JSON payloads with doubled quotes and commas, a line break inside a cell
//! about once per 1,000 rows, a 20 KB cell about once per 5,000 rows.

use crate::engine::{civil_from_days, days_from_civil};
use std::fs::File;
use std::io::{self, BufWriter, Write};

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const DEPTS: [&str; 5] = ["FIN", "HR", "IT", "OPS", "DEV"];
const PROCS: [&str; 8] = ["cmd.exe", "svchost.exe", "rundll32.exe", "conhost.exe", "wmiprvse.exe", "taskhostw.exe", "msiexec.exe", "net.exe"];
const PARENTS: [&str; 5] = ["services.exe", "explorer.exe", "winlogon.exe", "svchost.exe", "wininit.exe"];
const CMDS: [&str; 10] = [
    "cmd.exe /c whoami /all",
    "C:\\Windows\\System32\\svchost.exe -k netsvcs -p -s Schedule",
    "rundll32.exe shell32.dll,Control_RunDLL desk.cpl,,0",
    "net.exe group \"\"Domain Admins\"\" /domain",
    "C:\\Windows\\System32\\wbem\\wmiprvse.exe -secured -Embedding",
    "taskhostw.exe Install $(Arg0)",
    "msiexec.exe /i update.msi /qn REBOOT=ReallySuppress",
    "conhost.exe 0xffffffff -ForceV1",
    "C:\\Program Files\\Backup\\agent.exe --job nightly --target \\\\SRV-FILE-02\\backup$",
    "schtasks.exe /create /tn Updater /tr C:\\Users\\Public\\u.exe /sc minute /mo 15",
];
const PS: [&str; 3] = ["powershell", "PowerShell.exe", "POWERSHELL"];

fn kv(row: &mut Vec<u8>, key: &str, val: &[u8], last: bool) {
    row.extend_from_slice(b"\"\"");
    row.extend_from_slice(key.as_bytes());
    row.extend_from_slice(b"\"\":\"\"");
    row.extend_from_slice(val);
    row.extend_from_slice(if last { b"\"\"" } else { b"\"\"," });
}

/// Writes about `target` bytes. Returns (rows, bytes).
pub fn generate(path: &str, target: u64, seed: u64) -> io::Result<(u64, u64)> {
    let mut w = BufWriter::with_capacity(8 << 20, File::create(path)?);
    let header = b"RecordNumber,TimeCreated,EventId,Computer,UserName,Payload\r\n";
    w.write_all(header)?;
    let mut written = header.len() as u64;
    let mut rng = Rng(seed | 1);
    let mut row: Vec<u8> = Vec::with_capacity(32 << 10);
    let mut cmd: Vec<u8> = Vec::with_capacity(256);
    let day0 = days_from_civil(2026, 1, 1);
    let mut ticks = 0u64;
    let mut n = 0u64;

    while written < target {
        n += 1;
        row.clear();
        ticks += rng.below(5_000_000);
        let (secs, frac) = (ticks / 10_000_000, ticks % 10_000_000);
        let (y, m, d) = civil_from_days(day0 + (secs / 86400) as i64);
        let sod = secs % 86400;
        write!(row, "{n},{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}.{frac:07},", sod / 3600, sod / 60 % 60, sod % 60)?;

        let eid = match rng.below(100) {
            0..=4 => 4688,
            5..=34 => 4624,
            35..=54 => 4634,
            55..=69 => 4672,
            70..=79 => 5156,
            80..=89 => 4663,
            _ => 1000 + rng.below(4000),
        };
        write!(row, "{eid},")?;
        match rng.below(10) {
            0 => write!(row, "SRV-DC-{:02},", rng.below(4))?,
            1..=2 => write!(row, "SRV-FILE-{:02},", rng.below(20))?,
            _ => write!(row, "WS-{}-{:03},", DEPTS[rng.below(5) as usize], rng.below(100))?,
        }
        match rng.below(100) {
            0..=2 => row.extend_from_slice(b"adm_ops,"),
            3..=4 => row.extend_from_slice(b"adm_root,"),
            5..=14 => row.extend_from_slice(b"SYSTEM,"),
            15..=24 => row.extend_from_slice(b"svc_backup,"),
            25..=29 => row.extend_from_slice(b"svc_sql,"),
            _ => write!(row, "user{:04},", rng.below(2000))?,
        }

        let kind = rng.below(5000);
        if kind == 0 {
            row.extend_from_slice(b"\"{\"\"Blob\"\":\"\"");
            for _ in 0..20_000 {
                row.push(B64[(rng.next() & 63) as usize]);
            }
            row.extend_from_slice(b"\"\"}\"");
        } else if kind < 500 {
            write!(row, "Service {} entered the running state", rng.below(300))?;
        } else {
            cmd.clear();
            if rng.below(50) == 0 {
                cmd.extend_from_slice(PS[rng.below(3) as usize].as_bytes());
                cmd.extend_from_slice(b" -nop -w hidden -enc ");
                for _ in 0..48 {
                    cmd.push(B64[(rng.next() & 63) as usize]);
                }
            } else {
                cmd.extend_from_slice(CMDS[rng.below(10) as usize].as_bytes());
            }
            if rng.below(1000) == 0 {
                cmd.extend_from_slice(b"\nsecond line of the command");
            }
            let logon = format!("0x{:X}", rng.below(0xFFFFFF));
            let mut proc_path = b"C:\\Windows\\System32\\".to_vec();
            proc_path.extend_from_slice(PROCS[rng.below(8) as usize].as_bytes());
            row.extend_from_slice(b"\"{\"\"EventData\"\":{");
            kv(&mut row, "NewProcessName", &proc_path, false);
            kv(&mut row, "CommandLine", &cmd, false);
            kv(&mut row, "ParentProcessName", PARENTS[rng.below(5) as usize].as_bytes(), false);
            kv(&mut row, "SubjectLogonId", logon.as_bytes(), true);
            row.extend_from_slice(b"}}\"");
        }
        row.extend_from_slice(b"\r\n");
        w.write_all(&row)?;
        written += row.len() as u64;
    }
    w.flush()?;
    Ok((n, written))
}
