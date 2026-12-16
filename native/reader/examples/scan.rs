//! Times a backward scan of the last N MiB of a transcript: raw lines, parsed
//! lines, and the conversation page. Usage: scan <path> <MiB> [agent]

use std::time::Instant;
use wired_reader::lines::Backward;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = std::path::Path::new(&args[1]);
    let mib: u64 = args[2].parse().unwrap();
    let agent = args.get(3).map_or("codex", String::as_str);
    let size = std::fs::metadata(path).unwrap().len();
    let floor = size.saturating_sub(mib << 20);

    let start = Instant::now();
    let file = std::fs::File::open(path).unwrap();
    let (mut lines, mut parsed, mut kept, mut big) = (0, 0, 0, 0u64);
    for line in Backward::new(file, floor, size) {
        lines += 1;
        if let Some(value) = line.value {
            parsed += 1;
            if wired_reader::conversation::compact(agent, value).is_some() {
                kept += 1;
            }
        }
        let _ = &mut big;
    }
    println!("scan+parse {} MiB: {:?} lines {lines} parsed {parsed} kept {kept}", mib, start.elapsed());

    let start = Instant::now();
    let mut file = std::fs::File::open(path).unwrap();
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(floor)).unwrap();
    let mut data = Vec::new();
    file.read_to_end(&mut data).unwrap();
    let read = start.elapsed();
    let mut count = 0;
    for line in data.split(|b| *b == b'\n') {
        if wired_reader::lines::parse_slice(line).is_some() {
            count += 1;
        }
    }
    println!("read {:?}, parse in memory {:?} ({count} lines)", read, start.elapsed() - read);
    let start = Instant::now();
    for line in data.split(|b| *b == b'\n') {
        let _ = serde_json::from_slice::<serde::de::IgnoredAny>(line);
    }
    println!("validate only {:?}", start.elapsed());

    let start = Instant::now();
    let page = wired_reader::conversation::read_conversation(path, agent, None).unwrap();
    println!("page: {:?} messages {} before {}", start.elapsed(), page["messages"].as_array().unwrap().len(), page["before"]);
}
