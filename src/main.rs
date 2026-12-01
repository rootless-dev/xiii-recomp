mod analysis;
mod cpu;
mod disc;
mod extract;
mod ishield;
mod pe;

use std::path::Path;
use std::process::ExitCode;

use anyhow::{Result, bail};

const USAGE: &str = "usage:
  xiii-recomp list <discs-dir>               list disc and cabinet contents
  xiii-recomp extract <discs-dir> <out-dir> [English|French|Spanish]
                                             rebuild the installed game tree
  xiii-recomp pe <file>                      describe a game executable or DLL
  xiii-recomp analyze <file>... [--json <out>] [--unexplained <n>]
                                             find functions and blocks, report coverage";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<()> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["list", discs] => list(Path::new(discs)),
        ["extract", discs, out] | ["extract", discs, out, _] => {
            let language = args.get(3).copied().unwrap_or(extract::LANGUAGES[0]);
            let set = extract::DiscSet::open(Path::new(discs))?;
            let summary = extract::extract(&set, language, Path::new(out))?;
            println!("extracted {} files, {} bytes, all checksums ok", summary.files, summary.bytes);
            Ok(())
        }
        ["pe", file] => pe_info(Path::new(file)),
        ["analyze", rest @ ..] if !rest.is_empty() => analyze(rest),
        _ => bail!("{USAGE}"),
    }
}

fn analyze(args: &[&str]) -> Result<()> {
    let mut files = Vec::new();
    let mut json = None;
    let mut limit = 20;
    let mut iter = args.iter();
    while let Some(&arg) = iter.next() {
        match arg {
            "--json" => json = Some(*iter.next().ok_or_else(|| anyhow::anyhow!("{USAGE}"))?),
            "--unexplained" => limit = iter.next().ok_or_else(|| anyhow::anyhow!("{USAGE}"))?.parse()?,
            file => files.push(Path::new(file)),
        }
    }
    if files.is_empty() {
        bail!("{USAGE}");
    }
    let mut total = analysis::Features::default();
    let mut modules = std::collections::BTreeMap::new();
    for file in files {
        let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("image");
        let image = pe::Image::parse(name, &std::fs::read(file)?)?;
        let result = analysis::analyze(&image)?;
        print!("{}", analysis::format_summary(&image, &result, limit));
        total.add(&result.features);
        modules.insert(image.name.clone(), result);
    }
    print!("{}", analysis::format_features(&total));
    if let Some(path) = json {
        std::fs::write(path, serde_json::to_vec(&modules)?)?;
    }
    Ok(())
}

fn pe_info(file: &Path) -> Result<()> {
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("image");
    let image = pe::Image::parse(name, &std::fs::read(file)?)?;
    println!(
        "{} base {:#x} size {:#x} entry {:#x} dll {}",
        image.name, image.base, image.size_of_image, image.entry, image.is_dll
    );
    for s in &image.sections {
        println!(
            "  {:<8} rva {:#08x} vsize {:#08x} code {} writable {}",
            s.name,
            s.rva,
            s.virtual_size,
            s.is_code(),
            s.is_writable()
        );
    }
    println!(
        "  {} imports, {} exports, {} relocations",
        image.imports.len(),
        image.exports.len(),
        image.relocs.len()
    );
    Ok(())
}

fn list(discs: &Path) -> Result<()> {
    let set = extract::DiscSet::open(discs)?;
    for disc in &set.discs {
        println!("{} [{}]: {} files", disc.image().display(), disc.volume, disc.files.len());
    }
    let cabinet = set.cabinet()?;
    println!("InstallShield cabinet v{}", cabinet.major_version);
    for group in &cabinet.groups {
        println!("group {:?}: files {}..={}", group.name, group.first_file, group.last_file);
    }
    for entry in cabinet.files.iter().filter(|e| e.is_valid()) {
        let group = cabinet.group_of(entry).map_or("-", |g| g.name.as_str());
        println!("{:>12} vol{} [{group}] {}", entry.expanded_size, entry.volume, entry.path);
    }
    Ok(())
}
