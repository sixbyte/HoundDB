//! Tables for `lookup`, `join` and `eventstats`: rows are found by exact value or, for `lookup`, by network.
use crate::{codec::put_bytes, eval::Net, search::V};
use rustc_hash::FxHashMap;
use std::path::Path;

type R<T> = Result<T, String>;
/// The rows of a file or of a search with an index over some of its columns.
#[derive(Debug)]
pub struct Table { pub columns: Vec<String>, cells: Vec<V>, at: FxHashMap<Vec<u8>, u32>, /** by length of the mask, longest first */ nets: Vec<(Net, FxHashMap<u128, u32>)>, fold: bool }
impl Table {
    /// `name` is the file in `dir`, with or without `.csv`. `keys`: the columns to search. If a value occurs
    /// more than once, its first row counts. `fold`: ignore the case of ASCII letters.
    pub fn load(dir: &Path, name: &str, keys: &[String], fold: bool) -> R<Table> {
        if name.starts_with('.') || !name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.')) { return Err(format!("lookup: `{name}` is not the name of a file in the directory for lookups")) }
        let file = dir.join(if name.ends_with(".csv") { name.into() } else { format!("{name}.csv") });
        let b = std::fs::read(&file).map_err(|e| format!("lookup: {name}: {}", if e.kind() == std::io::ErrorKind::NotFound { "there is no such table".into() } else { e.to_string() }))?;
        Table::parse(&b, keys, fold).map_err(|e| format!("lookup: {name}: {e}"))
    }
    fn parse(b: &[u8], keys: &[String], fold: bool) -> R<Table> {
        let (mut cells, mut columns): (Vec<Box<[u8]>>, Vec<String>) = (vec![], vec![]);
        let mut p = if b.starts_with(b"\xEF\xBB\xBF") { 3 } else { 0 };
        let mut line = 1;
        while p < b.len() {
            let (from, start) = (cells.len(), line);
            loop {
                let mut v = vec![];
                if b.get(p) == Some(&b'"') {
                    p += 1;
                    loop {
                        match b.get(p) {
                            None => return Err(format!("line {start}: a quote is not closed")),
                            Some(b'"') if b.get(p + 1) == Some(&b'"') => { v.push(b'"'); p += 2 }
                            Some(b'"') => { p += 1; break }
                            Some(&c) => { line += (c == b'\n') as usize; v.push(c); p += 1 }
                        }
                    }
                    if !matches!(b.get(p), None | Some(b',' | b'\r' | b'\n')) { return Err(format!("line {line}: text behind a closing quote")) }
                } else { while p < b.len() && !matches!(b[p], b',' | b'\r' | b'\n') { v.push(b[p]); p += 1 } }
                cells.push(v.into());
                if b.get(p) == Some(&b',') { p += 1 } else { break }
            }
            if b.get(p) == Some(&b'\r') { p += 1 }
            if b.get(p) == Some(&b'\n') { p += 1 } else if p < b.len() { return Err(format!("line {line}: a line break is incomplete")) }
            line += 1;
            // An empty line is none.
            if cells.len() == from + 1 && cells[from].is_empty() { cells.pop(); continue }
            if columns.is_empty() { columns = cells.drain(..).map(|c| String::from_utf8_lossy(&c).trim().to_string()).collect() }
            else if cells.len() - from != columns.len() { return Err(format!("line {start} has {} values, but there are {} columns", cells.len() - from, columns.len())) }
        }
        if columns.is_empty() { return Err("the file is empty; the first line must name the columns".into()) }
        let cells = cells.into_iter().map(|c| if c.is_empty() { V::Null } else { V::Str(c.into()) }).collect();
        Table::new(columns, cells, keys, fold, true)
    }
    /// `cells`: row after row. `nets`: a value that is written as a network stands for the addresses in it.
    pub fn new(columns: Vec<String>, cells: Vec<V>, keys: &[String], fold: bool, nets: bool) -> R<Table> {
        let mut t = Table { columns, cells, at: Default::default(), nets: vec![], fold };
        let k = keys.iter().map(|k| t.column(k)).collect::<R<Vec<_>>>()?;
        for r in 0..t.cells.len() / t.columns.len().max(1) {
            if k.iter().any(|&c| t.cell(r as u32, c).is_null()) { continue }
            let v: Vec<Vec<u8>> = k.iter().map(|&c| t.cell(r as u32, c).text()).collect();
            let v: Vec<&[u8]> = v.iter().map(|v| &v[..]).collect();
            let net = if let (true, [v]) = (nets, &v[..]) { if v.contains(&b'/') { Net::parse(v) } else { None } } else { None };
            t.at.entry(t.key(&v)).or_insert(r as u32);
            if let Some(n) = net {
                let i = t.nets.iter().position(|x| x.0.like(&n)).unwrap_or_else(|| { t.nets.push((n, Default::default())); t.nets.len() - 1 });
                t.nets[i].1.entry(n.addr()).or_insert(r as u32);
            }
        }
        t.nets.sort_by_key(|x| std::cmp::Reverse(x.0.bits()));
        Ok(t)
    }
    pub fn column(&self, n: &str) -> R<usize> { self.columns.iter().position(|c| c == n).ok_or_else(|| format!("there is no column `{n}`; available: {}", self.columns.join(", "))) }
    fn key(&self, v: &[&[u8]]) -> Vec<u8> {
        let mut k = vec![];
        v.iter().for_each(|v| put_bytes(&mut k, v));
        if self.fold { k.make_ascii_lowercase() }
        k
    }
    /// Row with these values, else the row with the smallest network that holds the address.
    pub fn find(&self, v: &[&[u8]]) -> Option<u32> {
        if let Some(&r) = self.at.get(&self.key(v)) { return Some(r) }
        if self.nets.is_empty() { return None }
        let a = Net::parse(v[0]).filter(|_| !v[0].contains(&b'/'))?;
        self.nets.iter().find_map(|(n, m)| m.get(&n.cut(&a)?).copied())
    }
    pub fn cell(&self, row: u32, c: usize) -> &V { &self.cells[row as usize * self.columns.len() + c] }
}
