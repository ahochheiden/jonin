#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDepfile {
    pub outputs: Vec<String>,
    pub inputs: Vec<String>,
}

/// Parse a GCC/Clang Makefile style `.d` depfile.
pub fn parse_depfile(input: &str) -> Result<ParsedDepfile, &'static str> {
    let bytes = input.as_bytes();
    let mut pos = 0usize;
    let mut outputs = Vec::new();
    let mut inputs = Vec::new();
    let mut seen_colon = false;
    let mut token = String::new();

    while pos < bytes.len() {
        skip_depfile_ws(bytes, &mut pos);
        if pos >= bytes.len() {
            break;
        }
        if bytes[pos] == b'#' {
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        if bytes[pos] == b'\n' || bytes[pos] == b'\r' {
            pos += 1;
            if seen_colon && !outputs.is_empty() {
                break;
            }
            continue;
        }

        token.clear();
        let mut hit_colon = false;
        while pos < bytes.len() {
            let b = bytes[pos];
            match b {
                b' ' | b'\t' | b'\r' | b'\n' => break,
                b':' if !seen_colon => {
                    // Preserve Windows drive letter `C:\...` or `C:/...`.
                    if token.len() == 1
                        && token.as_bytes()[0].is_ascii_alphabetic()
                        && pos + 1 < bytes.len()
                        && (bytes[pos + 1] == b'/' || bytes[pos + 1] == b'\\')
                    {
                        token.push(':');
                        pos += 1;
                        continue;
                    }
                    hit_colon = true;
                    pos += 1;
                    break;
                }
                b'\\' => {
                    if pos + 1 >= bytes.len() {
                        token.push('\\');
                        pos += 1;
                        break;
                    }
                    let next = bytes[pos + 1];
                    match next {
                        b'\n' => {
                            pos += 2;
                            break;
                        }
                        b'\r' if pos + 2 < bytes.len() && bytes[pos + 2] == b'\n' => {
                            pos += 3;
                            break;
                        }
                        b' ' | b'#' | b':' | b'[' | b']' | b'|' | b'\\' => {
                            token.push(next as char);
                            pos += 2;
                        }
                        _ => {
                            token.push('\\');
                            pos += 1;
                        }
                    }
                }
                b'$' if pos + 1 < bytes.len() && bytes[pos + 1] == b'$' => {
                    token.push('$');
                    pos += 2;
                }
                _ => {
                    let ch = input[pos..].chars().next().ok_or("invalid UTF-8")?;
                    token.push(ch);
                    pos += ch.len_utf8();
                }
            }
        }

        if !token.is_empty() {
            if seen_colon {
                inputs.push(token.clone());
            } else {
                outputs.push(token.clone());
            }
        }
        if hit_colon {
            seen_colon = true;
        }
    }

    if !seen_colon {
        return Err("missing ':' in depfile");
    }
    Ok(ParsedDepfile { outputs, inputs })
}

fn skip_depfile_ws(bytes: &[u8], pos: &mut usize) {
    loop {
        while *pos < bytes.len() && (bytes[*pos] == b' ' || bytes[*pos] == b'\t') {
            *pos += 1;
        }
        if *pos + 1 < bytes.len() && bytes[*pos] == b'\\' {
            if bytes[*pos + 1] == b'\n' {
                *pos += 2;
                continue;
            }
            if *pos + 2 < bytes.len() && bytes[*pos + 1] == b'\r' && bytes[*pos + 2] == b'\n' {
                *pos += 3;
                continue;
            }
        }
        break;
    }
}

pub const DEFAULT_MSVC_DEPS_PREFIX: &str = "Note: including file:";

/// Split MSVC `/showIncludes` lines out of compiler output into `(filtered_output, includes)`.
pub fn parse_msvc_show_includes(output: &str, prefix: Option<&str>) -> (String, Vec<String>) {
    let prefix = prefix.unwrap_or(DEFAULT_MSVC_DEPS_PREFIX);
    let mut filtered = String::with_capacity(output.len());
    let mut includes = Vec::new();

    for line in output.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let path = rest.trim_start();
            if !path.is_empty() {
                includes.push(path.to_owned());
            }
        } else {
            filtered.push_str(line);
        }
    }

    (filtered, includes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depfile_parses_continuations_escapes_and_windows_drive() {
        let input = "obj/a.o: src/a.c \\\n  C:/inc/my\\ dir/hdr.h \\\r\n  inc/$$ver.h\n";
        let parsed = parse_depfile(input).expect("parse depfile");
        assert_eq!(parsed.outputs, vec!["obj/a.o"]);
        assert_eq!(
            parsed.inputs,
            vec!["src/a.c", "C:/inc/my dir/hdr.h", "inc/$ver.h"]
        );
    }

    #[test]
    fn depfile_rejects_missing_colon() {
        assert_eq!(
            parse_depfile("obj/a.o src/a.c\n").expect_err("missing colon"),
            "missing ':' in depfile"
        );
    }

    #[test]
    fn msvc_show_includes_filters_output_and_collects_paths() {
        let raw = "main.cpp\r\nNote: including file: C:\\SDK\\stdio.h\r\nNote: including file:   D:\\src\\foo.h\r\nwarning C4100: unreferenced\r\n";
        let (filtered, includes) = parse_msvc_show_includes(raw, None);
        assert_eq!(filtered, "main.cpp\r\nwarning C4100: unreferenced\r\n");
        assert_eq!(includes, vec![r"C:\SDK\stdio.h", r"D:\src\foo.h"]);
    }
}
