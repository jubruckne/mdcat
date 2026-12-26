// Copyright 2020 Sebastian Wiesner <sebastian@swsnr.de>

// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.

//! Test the command line interface of mdcat

#![deny(warnings, clippy::all)]

mod cli {
    use std::ffi::OsStr;
    use std::io::{Read, Write};
    use std::process::{Command, Output, Stdio};

    fn cargo_mdcat() -> Command {
        thread_local! {
            static CONFIG_DIR: tempfile::TempDir =
                tempfile::tempdir().expect("create isolated mdcat config directory");
        }

        CONFIG_DIR.with(|directory| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_mdcat"));
            command.env("XDG_CONFIG_HOME", directory.path());
            command
        })
    }

    fn run_cargo_mdcat<I, S>(args: I) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        cargo_mdcat().args(args).output().unwrap()
    }

    #[test]
    fn analyzer_requires_one_input_and_a_terminal() {
        let output = run_cargo_mdcat(["--analyzer", "sample/common-mark.md", "README.md"]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("requires exactly one input"));
        assert!(output.stdout.is_empty());
        for args in [
            vec!["--browse"],
            vec!["--analyzer"],
            vec!["--analyzer", "-"],
            vec!["--analyzer", "sample/common-mark.md"],
        ] {
            let output = run_cargo_mdcat(args);
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains("interactive terminal"));
            assert!(output.stdout.is_empty());
        }
        for flag in ["--paginate", "--no-pager", "--watch"] {
            let output = run_cargo_mdcat(["--analyzer", flag, "sample/common-mark.md"]);
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn viewer_restores_terminal_after_sigint() {
        assert_viewer_restores_terminal(Some(("INT", signal_hook::consts::SIGINT)));
    }

    #[cfg(unix)]
    #[test]
    fn viewer_restores_terminal_after_sigterm() {
        assert_viewer_restores_terminal(Some(("TERM", signal_hook::consts::SIGTERM)));
    }

    #[cfg(unix)]
    #[test]
    fn viewer_discards_late_input_on_quit() {
        assert_viewer_restores_terminal(None);
    }

    #[cfg(unix)]
    fn assert_viewer_restores_terminal(signal: Option<(&str, i32)>) {
        use std::fs::File;
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::ExitStatusExt;
        use std::time::{Duration, Instant};

        use nix::fcntl::{fcntl, FcntlArg, OFlag};
        use nix::pty::{openpty, Winsize};
        use nix::sys::termios::tcgetattr;

        let pty = openpty(
            &Winsize {
                ws_row: 24,
                ws_col: 80,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
            None,
        )
        .unwrap();
        let mut master = File::from(pty.master);
        let slave = File::from(pty.slave);
        fcntl(&master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).unwrap();
        let original_mode = tcgetattr(&slave).unwrap();
        let mut child = cargo_mdcat()
            .args(["--theme", "light", "sample/common-mark.md"])
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave.try_clone().unwrap())
            .spawn()
            .unwrap();

        let mut terminal_output = Vec::new();
        let mut exiting = false;
        let mut sent_late_input = false;
        let hidden_cursor = b"\x1b[?25l";
        let disabled_paste = b"\x1b[?2004l";
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            // The test holds the slave open to inspect its mode after the viewer exits.
            if let Err(error) = master.read_to_end(&mut terminal_output) {
                assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
            }
            if !exiting
                && terminal_output
                    .windows(hidden_cursor.len())
                    .any(|bytes| bytes == hidden_cursor)
            {
                if let Some((name, _)) = signal {
                    assert!(Command::new("kill")
                        .args(["-s", name, &child.id().to_string()])
                        .status()
                        .unwrap()
                        .success());
                } else {
                    master.write_all(b"q\x1b").unwrap();
                }
                exiting = true;
            }
            if !sent_late_input
                && terminal_output
                    .windows(disabled_paste.len())
                    .any(|bytes| bytes == disabled_paste)
            {
                // Simulate terminal input already in flight when reporting was disabled.
                std::thread::sleep(Duration::from_millis(10));
                if signal.is_none() {
                    master.write_all(b"[A").unwrap();
                }
                master.write_all(b"\x1b[<35;17;6M\x1b[I").unwrap();
                sent_late_input = true;
            }
            if let Some(status) = child.try_wait().unwrap() {
                let _ = master.read_to_end(&mut terminal_output);
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                child.wait().unwrap();
                panic!("Viewer did not exit");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(exiting, "Viewer did not draw a frame");
        if let Some((_, number)) = signal {
            assert_eq!(status.signal(), Some(number));
        } else {
            assert!(status.success());
        }
        let reset_position = |mode: u32| {
            let reset = format!("\x1b[?{mode}l");
            terminal_output
                .windows(reset.len())
                .position(|bytes| bytes == reset.as_bytes())
                .unwrap_or_else(|| panic!("Viewer did not reset terminal mode {mode}"))
        };
        let left_alternate_screen = reset_position(1049);
        for mode in [1000, 1002, 1003, 1004, 1006, 1015, 2004] {
            assert!(left_alternate_screen < reset_position(mode));
        }
        assert!(terminal_output
            .windows(6)
            .any(|bytes| bytes == b"\x1b[?25h"));
        assert_eq!(tcgetattr(&slave).unwrap(), original_mode);
        assert!(sent_late_input, "Did not send delayed input during cleanup");
        master.write_all(b"shell input\n").unwrap();
        let mut line = String::new();
        BufReader::new(&slave).read_line(&mut line).unwrap();
        assert_eq!(line, "shell input\n");
    }

    #[test]
    fn redirected_output_renders_without_browsing() {
        let output = run_cargo_mdcat(["--no-browse", "sample/common-mark.md"]);
        assert!(output.status.success());
        assert!(!output.stdout.is_empty());
        let output = run_cargo_mdcat(["sample/common-mark.md"]);
        assert!(output.status.success());
        assert!(!output.stdout.is_empty());
        let output = run_cargo_mdcat(["--browse", "--no-browse"]);
        assert!(!output.status.success());
    }

    #[test]
    fn unknown_binary_files_render_as_safe_hex_dumps() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["data", "data.other", "data.tsv", "data.png", "data.parquet"] {
            let path = dir.path().join(name);
            std::fs::write(&path, [0, 0x41, 0x1b, 0xff]).unwrap();
            let output = cargo_mdcat().arg(&path).output().unwrap();
            assert!(output.status.success(), "{name}");
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(text.starts_with("00000000  00 41 1B FF"), "{name} {text:?}");
            assert!(text.ends_with("|.A..|\n"));
            assert!(!text.contains('\x1b'));
        }
    }

    #[test]
    fn html_shows_static_content_and_accessible_labels() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index.html");
        std::fs::write(
            &path,
            r#"<head><style>hidden</style></head>
            <h1>Light &amp; Shadow</h1>
            <canvas aria-label="Move the sun."></canvas>
            <button aria-label="Restart"><svg></svg></button>
            <kbd>Space</kbd>
            <img src="decoration.svg" alt="">
            <a href="sun.svg">Sun</a><script>hidden()</script>"#,
        )
        .unwrap();
        let output = cargo_mdcat()
            .args(["--no-colour", "--no-pager"])
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        for expected in [
            "Light & Shadow",
            "Move the sun.",
            "Restart",
            "⟦Space⟧",
            "Sun",
            "sun.svg",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert!(!text.contains("hidden") && !text.contains("decoration.svg"));
    }

    #[test]
    fn html_css_applies_local_styles_and_keeps_plain_output_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.html");
        std::fs::write(
            dir.path().join("theme.css"),
            r#":root { --ink: #123456 }
               body { color: var(--ink); background: #102030 }
               .touch { display: none }
               @media (pointer:coarse) { .touch { display:block } }
               main .key--primary { font-weight: bold; text-transform: uppercase }
               #label { color: #fedcba !important }"#,
        )
        .unwrap();
        std::fs::write(
            &path,
            r#"<link rel="stylesheet" href="theme.css?v=2">
               <style>.extra { visibility:hidden } a { font-style:italic }</style>
               <main><p>Body <span class="key--primary">Jump</span>
               <a id="label" style="color:red" href="sun.svg">Sun</a></p>
               <p class="touch">Touch</p><p class="extra">Extra</p>
               <script>bad()</script><pre>Literal &lt;tag&gt;</pre></main>"#,
        )
        .unwrap();
        for mode in ["--ansi", "--no-colour"] {
            let output = cargo_mdcat()
                .current_dir(dir.path())
                .args(["--no-pager", mode, "index.html"])
                .output()
                .unwrap();
            assert!(output.status.success());
            let text = String::from_utf8(output.stdout).unwrap();
            for expected in ["Body", "JUMP", "Sun", "sun.svg", "Literal"] {
                assert!(text.contains(expected), "{text:?}");
            }
            for hidden in ["Touch", "Extra", "bad()", "mdcat-s", "mdcat-run"] {
                assert!(!text.contains(hidden), "{text:?}");
            }
            if mode == "--ansi" {
                for sgr in [
                    "38;2;18;52;86",
                    "48;2;16;32;48",
                    "38;2;254;220;186",
                    "\x1b[1m",
                    "\x1b[3m",
                ] {
                    assert!(text.contains(sgr), "{sgr} missing in {text:?}");
                }
            } else {
                assert!(!text.contains('\x1b'));
            }
        }
    }

    #[test]
    fn web_page_follows_redirects_and_applies_mobile_stylesheet() {
        use std::{io::BufRead, net::TcpListener};
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = server.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            for (path, response) in [
                (
                    "/news",
                    "302 Found\r\nLocation: /site/news\r\n\r\nignored body",
                ),
                (
                    "/site/news",
                    concat!(
                        "200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\r\n",
                        "<link rel=stylesheet href=theme.css><span class=desktop>WideContent</span><script>hidden()</script>",
                        "<table><tr><td><table><tr><td>1.</td><td>",
                        "<a href='item?id=7&amp;x=2'>Story</a></td></tr></table></td></tr></table>",
                        "<a href='file:///tmp/private'>Local</a><img src='extra.png' alt='Icon'>",
                        "<a href='?p=2'>More</a>"
                    ),
                ),
                ("/site/theme.css", "200 OK\r\nContent-Type: text/css\r\n\r\n@media (max-width: 500px){.desktop{display:none}}"),
            ] {
                let (mut socket, _) = server.accept().unwrap();
                let mut lines = std::io::BufReader::new(&socket).lines();
                assert_eq!(
                    lines.next().unwrap().unwrap(),
                    format!("GET {path} HTTP/1.1")
                );
                for line in lines {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                write!(socket, "HTTP/1.0 {response}").unwrap();
            }
        });
        let result = cargo_mdcat()
            .env("NO_PROXY", "127.0.0.1")
            .args(["--no-pager", "--no-colour"])
            .arg(format!("http://{host}/news"))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        worker.join().unwrap();
        let text = String::from_utf8(result.stdout).unwrap();
        assert!(text.contains("1. Story"), "{text}");
        assert!(
            text.contains(&format!("http://{host}/site/item?id=7&x=2")),
            "{text}"
        );
        assert!(
            text.contains(&format!("http://{host}/site/news?p=2")),
            "{text}"
        );
        assert!(text.contains("Icon"));
        for unwanted in [
            "file://",
            "hidden()",
            "ignored body",
            "WideContent",
            "theme.css",
        ] {
            assert!(!text.contains(unwanted), "{text}");
        }
    }

    #[test]
    fn local_mode_rejects_web_pages_before_connecting() {
        let result = run_cargo_mdcat(["--local", "https://example.invalid/news"]);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("disabled by --local"));
    }

    #[test]
    fn svg_direct_output_without_graphics_preserves_source() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sun.svg");
        let source = r#"<svg xmlns="http://www.w3.org/2000/svg"><circle r="10"/></svg>"#;
        std::fs::write(&path, source).unwrap();
        let output = cargo_mdcat()
            .args(["--no-colour", "--no-pager"])
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, source.as_bytes());
    }

    #[test]
    fn tsv_renders_literal_cells_and_keeps_columns_from_ragged_rows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("audit.TSV");
        std::fs::write(
            &path,
            "\u{feff}Crate\tVersion\r\n短\t\t**extra|value**\r\ndemo\t:smile:\r\nlast\t\t\r\n",
        )
        .unwrap();
        let output = cargo_mdcat()
            .args(["--no-colour", "--no-pager", "--tabs=4", "--emoji"])
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success());
        let rendered = String::from_utf8(output.stdout).unwrap();
        assert!(!rendered.contains(['\u{feff}', '\r', '\t']));
        assert!(rendered.contains("Crate  Version"), "{rendered}");
        assert!(
            rendered.contains("短              **extra|value**"),
            "{rendered}"
        );
        assert!(rendered.contains("demo   :smile:"), "{rendered}");
        assert!(rendered.contains("last"), "{rendered}");
    }

    #[test]
    fn show_help() {
        let output = run_cargo_mdcat(["--help"]);
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        assert!(
            output.status.success(),
            "non-zero exit code: {:?}",
            output.status,
        );
        assert!(output.stderr.is_empty());
        assert!(stdout.contains("See 'man 1 mdcat' for more information."));
    }

    #[test]
    fn long_version_includes_license() {
        let output = run_cargo_mdcat(["--version"]);
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        assert!(
            output.status.success(),
            "non-zero exit code: {:?}",
            output.status,
        );
        assert!(output.stderr.is_empty());
        assert!(
            stdout.contains("This program is subject to the terms of the Mozilla Public License,")
        );
    }

    #[test]
    fn file_list_fail_late() {
        let output = run_cargo_mdcat(["does-not-exist", "sample/common-mark.md"]);
        let stderr = std::str::from_utf8(&output.stderr).unwrap();
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        assert!(!output.status.success());
        // We failed to read the first file but still printed the second.
        assert!(
            stderr.contains("Error: does-not-exist:") && stderr.contains("(os error 2)"),
            "Stderr: {stderr}",
        );
        assert!(stdout.contains("CommonMark sample document"));
    }

    #[test]
    fn file_list_fail_fast() {
        let output = run_cargo_mdcat(["--fail", "does-not-exist", "sample/common-mark.md"]);
        let stderr = std::str::from_utf8(&output.stderr).unwrap();
        assert!(!output.status.success());
        // We failed to read the first file and exited early, so nothing was printed at all
        assert!(
            stderr.contains("Error: does-not-exist:") && stderr.contains("(os error 2)"),
            "Stderr: {stderr}",
        );
        assert!(output.stdout.is_empty());
    }

    #[test]
    fn toc_lists_headings_before_content() {
        let output = run_cargo_mdcat(["--no-colour", "--toc", "sample/common-mark.md"]);
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        assert!(output.status.success());
        let toc_pos = stdout
            .find("Table of Contents")
            .expect("TOC heading missing");
        let content_pos = stdout
            .find("CommonMark sample document")
            .expect("document content missing");
        assert!(
            toc_pos < content_pos,
            "TOC must come before the document content"
        );
        assert!(stdout.contains("common-mark.md#basic-inline-formatting"));
    }

    #[test]
    fn toc_on_stdin_has_no_links() {
        let mut child = cargo_mdcat()
            .args(["--no-colour", "--toc", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        write!(child.stdin.take().unwrap(), "# One\n\n# Two\n").unwrap();
        let output = child.wait_with_output().unwrap();
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        assert!(output.status.success());
        assert!(stdout.contains("Table of Contents"));
        assert!(!stdout.contains(".md#"));
    }

    #[test]
    fn tabs_flag_expands_tabs_in_code_blocks() {
        let mut child = cargo_mdcat()
            .args(["--no-colour", "--tabs", "4", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        write!(child.stdin.take().unwrap(), "```\na\tb\n```\n").unwrap();
        let output = child.wait_with_output().unwrap();
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        assert!(output.status.success());
        assert!(
            !stdout.contains('\t'),
            "tabs should be expanded: {stdout:?}"
        );
        assert!(
            stdout.contains("a   b"),
            "expected tab-stop-aligned spaces: {stdout:?}"
        );
    }

    #[test]
    fn frontmatter_is_stripped_by_default() {
        let mut child = cargo_mdcat()
            .args(["--no-colour", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        write!(
            child.stdin.take().unwrap(),
            "---\ntitle: My Post\n---\n\n# Hello\n"
        )
        .unwrap();
        let output = child.wait_with_output().unwrap();
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        assert!(output.status.success());
        assert!(
            !stdout.contains("title") && !stdout.contains("My Post"),
            "frontmatter should be stripped by default: {stdout:?}"
        );
    }

    #[test]
    fn frontmatter_flag_renders_a_table() {
        let mut child = cargo_mdcat()
            .args(["--no-colour", "--frontmatter", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        write!(
            child.stdin.take().unwrap(),
            "---\ntitle: My Post\n---\n\n# Hello\n"
        )
        .unwrap();
        let output = child.wait_with_output().unwrap();
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        assert!(output.status.success());
        assert!(
            stdout.contains("title") && stdout.contains("My Post"),
            "expected a frontmatter table: {stdout:?}"
        );
        assert!(stdout.contains("Hello"));
    }

    #[test]
    fn frontmatter_flag_falls_back_to_stripping_non_mapping_frontmatter() {
        let mut child = cargo_mdcat()
            .args(["--no-colour", "--frontmatter", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        write!(
            child.stdin.take().unwrap(),
            "---\njust a scalar string\n---\n\n# Hello\n"
        )
        .unwrap();
        let output = child.wait_with_output().unwrap();
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        assert!(output.status.success());
        assert!(
            !stdout.contains("scalar"),
            "non-mapping frontmatter should fall back to stripping: {stdout:?}"
        );
        assert!(stdout.contains("Hello"));
    }

    #[test]
    fn without_tabs_flag_tabs_pass_through_unchanged() {
        let mut child = cargo_mdcat()
            .args(["--no-colour", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        write!(child.stdin.take().unwrap(), "```\na\tb\n```\n").unwrap();
        let output = child.wait_with_output().unwrap();
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        assert!(output.status.success());
        assert!(stdout.contains('\t'), "tab should pass through: {stdout:?}");
    }

    fn image_markdown() -> String {
        let image = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("sample")
            .join("rust-logo-128x128.png");
        // Embed a proper `file://` URL rather than a native path: on Windows, a bare
        // `D:\...` path isn't valid relative-reference syntax, so resolving it as a
        // Markdown link destination fails and the image silently falls back to a
        // plain link instead of actually rendering.
        let url = url::Url::from_file_path(&image).expect("absolute path");
        format!("![alt]({url})\n")
    }

    #[test]
    fn image_file_argument_renders_using_terminal_image_protocol() {
        let output = run_cargo_mdcat([
            "--ansi",
            "--image-protocol=kitty",
            "--no-pager",
            "sample/rust-logo-128x128.png",
        ]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.windows(3).any(|bytes| bytes == b"\x1b_G"));
    }

    #[test]
    fn dot_file_argument_renders_inline_and_preserves_source_in_plain_output() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("dependency graph.DOT");
        let source = "# dependency graph\ndigraph { build -> test [label=\"run tests\"] }\n";
        std::fs::write(&path, source).unwrap();

        let output = cargo_mdcat()
            .args(["--ansi", "--image-protocol=kitty", "--no-pager"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.windows(3).any(|bytes| bytes == b"\x1b_G"));

        let output = cargo_mdcat()
            .args(["--no-colour", "--no-pager"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, source.as_bytes());
    }

    #[test]
    fn malformed_gv_file_reports_the_dot_parse_error() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("broken.gv");
        std::fs::write(&path, "digraph {\n  a -> ;\n}\n").unwrap();

        let output = cargo_mdcat()
            .args(["--ansi", "--image-protocol=kitty", "--no-pager"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("line 2, column"));
    }

    #[test]
    fn image_protocol_flag_overrides_env_var() {
        let mut child = cargo_mdcat()
            .args(["--ansi", "--image-protocol=kitty", "-"])
            .env("MDCAT_IMAGE_PROTOCOL", "none")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        write!(child.stdin.take().unwrap(), "{}", image_markdown()).unwrap();
        let output = child.wait_with_output().unwrap();
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        assert!(output.status.success());
        assert!(
            stdout.contains("\x1b_G"),
            "explicit --image-protocol should win over $MDCAT_IMAGE_PROTOCOL, got: {stdout:?}"
        );
    }

    #[test]
    fn image_protocol_flag_has_no_effect_when_paginating() {
        let mut child = cargo_mdcat()
            .args(["--paginate", "--image-protocol=kitty", "-"])
            .env("MDCAT_PAGER", "cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        write!(child.stdin.take().unwrap(), "{}", image_markdown()).unwrap();
        let output = child.wait_with_output().unwrap();
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        assert!(output.status.success());
        assert!(
            !stdout.contains("\x1b_G"),
            "paginated output should not contain a kitty graphics escape sequence when the \
             pager is a plain one that can't handle it (see GH-45), got: {stdout:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn image_protocol_flag_still_applies_when_paginating_with_lessi() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "mdcat-cli-test-lessi-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let lessi_path = dir.join("lessi");
        std::fs::write(&lessi_path, "#!/bin/sh\ncat\n").unwrap();
        std::fs::set_permissions(&lessi_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut child = cargo_mdcat()
            .args(["--paginate", "--image-protocol=kitty", "-"])
            .env("MDCAT_PAGER", &lessi_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        write!(child.stdin.take().unwrap(), "{}", image_markdown()).unwrap();
        let output = child.wait_with_output().unwrap();
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(output.status.success());
        assert!(
            stdout.contains("\x1b_G"),
            "lessi handles image escapes, so --image-protocol should still apply when \
             paginating through it, got: {stdout:?}"
        );
    }

    #[test]
    fn image_protocol_config_default_is_used_and_overridable() {
        let config_dir = std::env::temp_dir().join(format!(
            "mdcat-cli-test-config-{}-{}",
            std::process::id(),
            "image_protocol_config_default_is_used_and_overridable"
        ));
        std::fs::create_dir_all(config_dir.join("mdcat")).unwrap();
        std::fs::write(
            config_dir.join("mdcat/config.toml"),
            "[defaults]\nimage_protocol = \"kitty\"\n",
        )
        .unwrap();

        let run = |extra_args: &[&str]| {
            let mut child = cargo_mdcat()
                .args(["--ansi"])
                .args(extra_args)
                .arg("-")
                .env("XDG_CONFIG_HOME", &config_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            write!(child.stdin.take().unwrap(), "{}", image_markdown()).unwrap();
            let output = child.wait_with_output().unwrap();
            String::from_utf8(output.stdout).unwrap()
        };

        let from_config = run(&[]);
        assert!(
            from_config.contains("\x1b_G"),
            "config default should force kitty, got: {from_config:?}"
        );

        let overridden = run(&["--image-protocol=none"]);
        assert!(
            !overridden.contains("\x1b_G"),
            "explicit flag should override the config default, got: {overridden:?}"
        );

        std::fs::remove_dir_all(&config_dir).unwrap();
    }

    #[test]
    fn tabs_config_default_is_used_and_overridable() {
        let config_dir = std::env::temp_dir().join(format!(
            "mdcat-cli-test-config-{}-{}",
            std::process::id(),
            "tabs_config_default_is_used_and_overridable"
        ));
        std::fs::create_dir_all(config_dir.join("mdcat")).unwrap();
        std::fs::write(
            config_dir.join("mdcat/config.toml"),
            "[defaults]\ntabs = 4\n",
        )
        .unwrap();

        let run = |extra_args: &[&str]| {
            let mut child = cargo_mdcat()
                .args(["--no-colour"])
                .args(extra_args)
                .arg("-")
                .env("XDG_CONFIG_HOME", &config_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            write!(child.stdin.take().unwrap(), "```\na\tb\n```\n").unwrap();
            let output = child.wait_with_output().unwrap();
            String::from_utf8(output.stdout).unwrap()
        };

        let from_config = run(&[]);
        assert!(
            !from_config.contains('\t'),
            "config default should expand tabs, got: {from_config:?}"
        );

        std::fs::remove_dir_all(&config_dir).unwrap();
    }

    #[test]
    fn ignore_broken_pipe() {
        let mut child = cargo_mdcat()
            .stdin(Stdio::piped())
            // .arg("sample/common-mark.md")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let mut stdin = child.stdin.take().unwrap();
        let mut stderr = Vec::new();
        drop(child.stdout.take());

        writeln!(stdin, "Hello world").unwrap();
        drop(stdin);
        child
            .stderr
            .as_mut()
            .unwrap()
            .read_to_end(&mut stderr)
            .unwrap();
        let exit_code = child.wait().unwrap();

        similar_asserts::assert_eq!(String::from_utf8_lossy(&stderr), "");
        assert_eq!(exit_code.code().unwrap(), 0);
    }
}

/// Exercises `mdpick`, i.e. the multicall entry point invoked as `mdpick`.
///
/// Unix-only: relies on symlinks to fake `argv[0]` and on a `sh` script standing in for `fzf`.
#[cfg(unix)]
mod mdpick {
    use std::os::unix::fs::symlink;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Output};

    /// A scratch directory holding a `mdpick` symlink to the test binary and a stub `fzf`,
    /// cleaned up on drop.
    struct Sandbox {
        dir: std::path::PathBuf,
    }

    impl Sandbox {
        /// Set up a sandbox whose stub `fzf` runs `fzf_script` (a `sh` script body) and exposes
        /// `mdpick` on `$PATH`.
        fn new(fzf_script: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "mdcat-mdpick-test-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            symlink(env!("CARGO_BIN_EXE_mdcat"), dir.join("mdpick")).unwrap();
            let fzf_path = dir.join("fzf");
            std::fs::write(&fzf_path, format!("#!/bin/sh\n{fzf_script}\n")).unwrap();
            std::fs::set_permissions(&fzf_path, std::fs::Permissions::from_mode(0o755)).unwrap();
            Sandbox { dir }
        }

        fn run<I, S>(&self, args: I) -> Output
        where
            I: IntoIterator<Item = S>,
            S: AsRef<std::ffi::OsStr>,
        {
            let path = format!("{}:{}", self.dir.display(), std::env::var("PATH").unwrap());
            Command::new(self.dir.join("mdpick"))
                .args(args)
                .env("PATH", path)
                .env("XDG_CONFIG_HOME", &self.dir)
                .env("MDCAT_PAGER", "cat")
                .output()
                .unwrap()
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn renders_the_file_selected_in_fzf() {
        let sandbox = Sandbox::new("grep -m1 math");
        let output = sandbox.run(["sample", "--no-colour"]);
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        assert!(
            output.status.success(),
            "non-zero exit code: {:?}, stderr: {}",
            output.status,
            std::str::from_utf8(&output.stderr).unwrap(),
        );
        assert!(stdout.contains("Math rendering"), "stdout: {stdout}");
    }

    #[test]
    fn exits_cleanly_when_the_picker_is_cancelled() {
        let sandbox = Sandbox::new("cat >/dev/null; exit 130");
        let output = sandbox.run(["sample"]);
        assert!(output.status.success());
        assert!(output.stdout.is_empty());
    }

    #[test]
    fn errors_when_the_directory_has_no_markdown_files() {
        let sandbox = Sandbox::new("cat >/dev/null; echo should-not-be-selected");
        let empty = sandbox.dir.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let output = sandbox.run([empty.to_str().unwrap()]);
        let stderr = std::str::from_utf8(&output.stderr).unwrap();
        assert!(!output.status.success());
        assert!(stderr.contains("No Markdown files found"), "{stderr}");
    }

    #[test]
    fn errors_with_more_than_one_directory_argument() {
        let sandbox = Sandbox::new("cat >/dev/null");
        let output = sandbox.run(["sample", "sample2"]);
        assert!(!output.status.success());
        assert!(std::str::from_utf8(&output.stderr)
            .unwrap()
            .contains("at most one directory"));
    }
}
