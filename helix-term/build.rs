use helix_loader::grammar::{build_grammars, fetch_grammars};

const STRICT: bool = true;

fn main() {
    generate_builtin_icons();

    if std::env::var("HELIX_DISABLE_AUTO_GRAMMAR_BUILD").is_err() {
        fetch_grammars(STRICT).expect("Failed to fetch tree-sitter grammars");
        build_grammars(Some(std::env::var("TARGET").unwrap()), STRICT)
            .expect("Failed to compile tree-sitter grammars");
    }

    #[cfg(windows)]
    windows_rc::link_icon_in_windows_exe("../contrib/helix-256p.ico");
}

fn generate_builtin_icons() {
    use std::collections::{BTreeMap, HashSet};
    use std::fmt::Write as _;
    use std::path::PathBuf;

    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let source_path = manifest_dir.join("../runtime/icons.toml");
    println!("cargo:rerun-if-changed={}", source_path.display());

    let source = std::fs::read_to_string(&source_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", source_path.display()));

    fn parse_quoted(input: &str) -> (String, &str) {
        let mut chars = input.char_indices();
        assert_eq!(
            chars.next().map(|(_, c)| c),
            Some('"'),
            "expected '\"' in {input:?}"
        );
        let mut out = String::new();
        while let Some((idx, ch)) = chars.next() {
            match ch {
                '"' => return (out, &input[idx + 1..]),
                '\\' => {
                    let (_, esc) = chars.next().expect("unterminated escape");
                    match esc {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' | 'U' => {
                            let digits = if esc == 'u' { 4 } else { 8 };
                            let start = chars.next().expect("short unicode escape").0;
                            for _ in 1..digits {
                                chars.next().expect("short unicode escape");
                            }
                            let hex = &input[start..start + digits];
                            let code = u32::from_str_radix(hex, 16)
                                .unwrap_or_else(|e| panic!("invalid hex {hex:?}: {e}"));
                            out.push(char::from_u32(code).expect("invalid scalar value"));
                        }
                        other => panic!("unsupported escape \\{other} in icons.toml"),
                    }
                }
                other => out.push(other),
            }
        }
        panic!("unterminated string literal in {input:?}");
    }

    let mut section = "";
    let mut file_icons = BTreeMap::<String, char>::new();
    let mut file_stems = BTreeMap::<String, String>::new();
    let mut file_suffixes = BTreeMap::<String, String>::new();
    let mut language_icons = BTreeMap::<String, String>::new();
    let mut dir_collapsed: Option<String> = None;
    let mut dir_expanded: Option<String> = None;
    let mut named_dirs = BTreeMap::<String, (Option<String>, Option<String>)>::new();

    for raw_line in source.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = name.trim();
            continue;
        }
        let (key, rest) = parse_quoted(line);
        let rest = rest
            .trim_start()
            .strip_prefix('=')
            .expect("expected '='")
            .trim_start();
        match section {
            "file_icons" => {
                let (val, _) = parse_quoted(rest);
                let mut chars = val.chars();
                let glyph = chars.next().expect("empty icon glyph");
                assert!(
                    chars.next().is_none() && !glyph.is_control(),
                    "icon {key:?} must be a single non-control glyph"
                );
                assert!(file_icons.insert(key, glyph).is_none(), "duplicate icon id");
            }
            "file_stems" => {
                let (val, _) = parse_quoted(rest);
                assert!(
                    file_stems.insert(key.to_ascii_lowercase(), val).is_none(),
                    "duplicate file_stem"
                );
            }
            "file_suffixes" => {
                let (val, _) = parse_quoted(rest);
                assert!(
                    file_suffixes
                        .insert(key.to_ascii_lowercase(), val)
                        .is_none(),
                    "duplicate file_suffix"
                );
            }
            "language_icons" => {
                let (val, _) = parse_quoted(rest);
                assert!(
                    language_icons.insert(key, val).is_none(),
                    "duplicate language_icon"
                );
            }
            "directory_icons" => {
                let (val, _) = parse_quoted(rest);
                match key.as_str() {
                    "collapsed" => dir_collapsed = Some(val),
                    "expanded" => dir_expanded = Some(val),
                    other => panic!("unknown directory_icons key {other:?}"),
                }
            }
            "named_directory_icons" => {
                let inner = rest
                    .strip_prefix('{')
                    .expect("expected '{'")
                    .split('}')
                    .next()
                    .expect("expected '}'");
                let mut collapsed = None;
                let mut expanded = None;
                for part in inner.split(',') {
                    let part = part.trim();
                    if part.is_empty() {
                        continue;
                    }
                    let (field, val_str) = part.split_once('=').expect("expected field = value");
                    let (val, _) = parse_quoted(val_str.trim());
                    match field.trim() {
                        "collapsed" => collapsed = Some(val),
                        "expanded" => expanded = Some(val),
                        other => panic!("unknown named_directory_icons field {other:?}"),
                    }
                }
                assert!(
                    named_dirs
                        .insert(key.to_ascii_lowercase(), (collapsed, expanded))
                        .is_none(),
                    "duplicate named_directory_icon"
                );
            }
            other => panic!("unknown icons.toml section {other:?}"),
        }
    }

    // Validate built-in icon associations at build time rather than at runtime startup.
    let valid_ids: HashSet<&str> = file_icons.keys().map(String::as_str).collect();
    assert!(valid_ids.contains("default"), "missing default icon ID");
    let dir_collapsed = dir_collapsed.expect("missing directory_icons.collapsed");
    let dir_expanded = dir_expanded.expect("missing directory_icons.expanded");
    assert!(valid_ids.contains(dir_collapsed.as_str()));
    assert!(valid_ids.contains(dir_expanded.as_str()));
    for id in file_stems
        .values()
        .chain(file_suffixes.values())
        .chain(language_icons.values())
    {
        assert!(valid_ids.contains(id.as_str()), "unknown icon ID {id:?}");
    }
    for (c, e) in named_dirs.values() {
        for id in [c, e].into_iter().flatten() {
            assert!(valid_ids.contains(id.as_str()), "unknown icon ID {id:?}");
        }
    }

    let mut out = String::with_capacity(source.len());
    out.push_str("pub(super) const BUILTIN_FILE_ICONS: &[(&str, char)] = &[\n");
    for (id, glyph) in &file_icons {
        writeln!(out, "    ({id:?}, {glyph:?}),").unwrap();
    }
    out.push_str("];\n\npub(super) const BUILTIN_FILE_STEMS: &[(&str, &str)] = &[\n");
    for (k, v) in &file_stems {
        writeln!(out, "    ({k:?}, {v:?}),").unwrap();
    }
    out.push_str("];\n\npub(super) const BUILTIN_FILE_SUFFIXES: &[(&str, &str)] = &[\n");
    for (k, v) in &file_suffixes {
        writeln!(out, "    ({k:?}, {v:?}),").unwrap();
    }
    out.push_str("];\n\npub(super) const BUILTIN_LANGUAGE_ICONS: &[(&str, &str)] = &[\n");
    for (k, v) in &language_icons {
        writeln!(out, "    ({k:?}, {v:?}),").unwrap();
    }
    out.push_str("];\n\n");
    writeln!(
        out,
        "pub(super) const BUILTIN_DIR_COLLAPSED: &str = {dir_collapsed:?};"
    )
    .unwrap();
    writeln!(
        out,
        "pub(super) const BUILTIN_DIR_EXPANDED: &str = {dir_expanded:?};"
    )
    .unwrap();
    out.push_str(
        "\npub(super) type NamedDirIcons = (Option<&'static str>, Option<&'static str>);\n",
    );
    out.push_str("pub(super) const BUILTIN_NAMED_DIRECTORIES: &[(&str, NamedDirIcons)] = &[\n");
    for (k, (c, e)) in &named_dirs {
        writeln!(out, "    ({k:?}, ({c:?}, {e:?})),").unwrap();
    }
    out.push_str("];\n");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    std::fs::write(out_dir.join("builtin_icons.rs"), out)
        .expect("failed to write builtin_icons.rs");
}

#[cfg(windows)]
mod windows_rc {
    use std::io::prelude::Write;
    use std::{env, io, path::Path, path::PathBuf, process};

    pub(crate) fn link_icon_in_windows_exe(icon_path: &str) {
        let rc_exe = find_rc_exe().expect("Windows SDK is to be installed along with MSVC");

        let output = env::var("OUT_DIR").expect("Env var OUT_DIR should have been set by compiler");
        let output_dir = PathBuf::from(output);

        let rc_path = output_dir.join("resource.rc");
        write_resource_file(&rc_path, icon_path).unwrap();

        let resource_file = PathBuf::from(&output_dir).join("resource.lib");
        compile_with_toolkit_msvc(rc_exe, resource_file, rc_path);

        println!("cargo:rustc-link-search=native={}", output_dir.display());
        println!("cargo:rustc-link-lib=dylib=resource");
    }

    fn compile_with_toolkit_msvc(rc_exe: PathBuf, output: PathBuf, input: PathBuf) {
        let mut command = process::Command::new(rc_exe);
        let command = command.arg(format!(
            "/I{}",
            env::var("CARGO_MANIFEST_DIR")
                .expect("CARGO_MANIFEST_DIR should have been set by Cargo")
        ));

        let status = command
            .arg(format!("/fo{}", output.display()))
            .arg(format!("{}", input.display()))
            .output()
            .unwrap();

        println!(
            "RC Output:\n{}\n------",
            String::from_utf8_lossy(&status.stdout)
        );
        println!(
            "RC Error:\n{}\n------",
            String::from_utf8_lossy(&status.stderr)
        );
    }

    fn find_rc_exe() -> io::Result<PathBuf> {
        let find_reg_key = process::Command::new("reg")
            .arg("query")
            .arg(r"HKLM\SOFTWARE\Microsoft\Windows Kits\Installed Roots")
            .arg("/reg:32")
            .arg("/v")
            .arg("KitsRoot10")
            .output();

        match find_reg_key {
            Err(find_reg_key) => Err(io::Error::new(
                io::ErrorKind::Other,
                format!("Failed to run registry query: {}", find_reg_key),
            )),
            Ok(find_reg_key) => {
                if find_reg_key.status.code().unwrap() != 0 {
                    Err(io::Error::new(
                        io::ErrorKind::Other,
                        "Can not find Windows SDK",
                    ))
                } else {
                    let lines = String::from_utf8(find_reg_key.stdout)
                        .expect("Should be able to parse the output");
                    let mut lines: Vec<&str> = lines.lines().collect();
                    let mut rc_exe_paths: Vec<PathBuf> = Vec::new();
                    lines.reverse();
                    for line in lines {
                        if line.trim().starts_with("KitsRoot") {
                            let kit: String = line
                                .chars()
                                .skip(line.find("REG_SZ").unwrap() + 6)
                                .skip_while(|c| c.is_whitespace())
                                .collect();

                            let p = PathBuf::from(&kit);
                            let rc = if cfg!(target_arch = "x86_64") {
                                p.join(r"bin\x64\rc.exe")
                            } else {
                                p.join(r"bin\x86\rc.exe")
                            };

                            if rc.exists() {
                                println!("{:?}", rc);
                                rc_exe_paths.push(rc.to_owned());
                            }

                            if let Ok(bin) = p.join("bin").read_dir() {
                                for e in bin.filter_map(|e| e.ok()) {
                                    let p = if cfg!(target_arch = "x86_64") {
                                        e.path().join(r"x64\rc.exe")
                                    } else {
                                        e.path().join(r"x86\rc.exe")
                                    };
                                    if p.exists() {
                                        println!("{:?}", p);
                                        rc_exe_paths.push(p.to_owned());
                                    }
                                }
                            }
                        }
                    }
                    if rc_exe_paths.is_empty() {
                        return Err(io::Error::new(
                            io::ErrorKind::Other,
                            "Can not find Windows SDK",
                        ));
                    }

                    println!("{:?}", rc_exe_paths);
                    let rc_path = rc_exe_paths.pop().unwrap();

                    let rc_exe = if !rc_path.exists() {
                        if cfg!(target_arch = "x86_64") {
                            PathBuf::from(rc_path.parent().unwrap()).join(r"bin\x64\rc.exe")
                        } else {
                            PathBuf::from(rc_path.parent().unwrap()).join(r"bin\x86\rc.exe")
                        }
                    } else {
                        rc_path
                    };

                    println!("Selected RC path: '{}'", rc_exe.display());
                    Ok(rc_exe)
                }
            }
        }
    }

    fn write_resource_file(rc_path: &Path, icon_path: &str) -> io::Result<()> {
        let mut f = std::fs::File::create(rc_path)?;
        writeln!(f, "{} ICON \"{}\"", 1, icon_path)?;

        Ok(())
    }
}
