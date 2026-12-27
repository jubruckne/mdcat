//! Document loading and destination resolution for the built-in viewer.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use pulldown_cmark_mdcat::{expand_tabs, Environment};
use url::Url;

pub struct Document {
    pub path: PathBuf,
    pub title: Option<String>,
    pub source: String,
    pub input: String,
    unformatted_input: Option<String>,
    formatted_input: Option<String>,
    literal_source: bool,
    pub web: Option<Box<crate::web_view::WebView>>,
    pub environment: Environment,
    pub language: Option<String>,
    pub json: Option<crate::json_view::JsonView>,
    pub diff: Option<crate::diff_view::DiffView>,
    pub hex: Option<Box<crate::hex_view::HexView>>,
    pub parquet: Option<Box<mdcat::parquet_view::View>>,
    disassembly: Option<mdcat::build_view::Disassembly>,
    pub blame: Option<crate::blame_view::BlameView>,
    pub file_history: Option<crate::history_view::HistoryView>,
    pub tensor: Option<crate::tensor_view::TensorView>,
    pub suspended_source: Option<Box<crate::source_highlight::SuspendedSource>>,
    pub original_view: Option<(Box<Document>, usize, Option<String>)>,
    pub movie: bool,
    pub image: Option<crate::image_view::ImageSource>,
    pub is_directory: bool,
    pub is_build_view: bool,
    pub directory_view: Option<crate::directory_view::DirectoryView>,
    pub file_changes: Option<crate::file_changes::FileChanges>,
    project_root: Option<PathBuf>,
    pub commits: crate::git_links::GitLinks,
}

/// Parse an attached, positive, one-based source line number.
pub fn split_line_reference(reference: &str) -> Option<(&str, usize)> {
    let (path, line) = reference.rsplit_once(':')?;
    if path.is_empty()
        || path.contains(['#', '?'])
        || line.is_empty()
        || !line.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let line = line.parse::<usize>().ok().filter(|line| *line > 0)?;
    Some((path, line))
}

pub fn source_line(fragment: &str) -> Option<usize> {
    fragment
        .strip_prefix('L')?
        .parse::<usize>()
        .ok()
        .filter(|line| *line > 0)
}

pub(crate) fn source_language(extension: &str) -> &str {
    match extension {
        "h" | "hpp" | "hh" | "hxx" | "cc" | "cxx" | "metal" => "cpp",
        "py" => "python",
        "jsonl" | "ndjson" => "json",
        "gv" => "dot",
        "svg" => "xml",
        "htm" => "html",
        "txt" | "log" | "tsv" => "",
        other => other,
    }
}

impl Document {
    /// Open a viewer argument, optionally ending with a one-based `:line` suffix.
    pub fn load_argument(
        reference: &str,
        options: mdcat::RenderOptions,
    ) -> Result<(Self, Option<usize>)> {
        Self::load_argument_at(reference, options, &std::env::current_dir()?)
    }

    /// Open a pasted path, expanding the current user's home directory.
    pub fn load_pasted_argument(
        reference: &str,
        options: mdcat::RenderOptions,
    ) -> Result<(Self, Option<usize>)> {
        let result = Self::load_argument_with_home(
            reference,
            options,
            &std::env::current_dir()?,
            std::env::var_os("HOME")
                .as_deref()
                .map(std::path::Path::new),
        );
        match result {
            Err(error)
                if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                }) =>
            {
                bail!("No such file or directory: {reference}")
            }
            result => result,
        }
    }

    fn load_argument_at(
        reference: &str,
        options: mdcat::RenderOptions,
        directory: &std::path::Path,
    ) -> Result<(Self, Option<usize>)> {
        Self::load_argument_with_home(reference, options, directory, None)
    }

    fn load_argument_with_home(
        reference: &str,
        options: mdcat::RenderOptions,
        directory: &std::path::Path,
        home: Option<&std::path::Path>,
    ) -> Result<(Self, Option<usize>)> {
        if let Some(url) = mdcat::resources::web_url(reference) {
            return Ok((Self::load_web(url, options)?, None));
        }
        let resolve = |path: &str| match (home, path.strip_prefix("~/")) {
            (Some(home), Some(rest)) => home.join(rest),
            (Some(home), None) if path == "~" => home.to_path_buf(),
            _ => directory.join(path),
        };
        if !resolve(reference).exists()
            && ((7..=40).contains(&reference.len()) || reference.len() == 64)
            && reference.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            let root = directory
                .ancestors()
                .find(|path| path.join(".git").exists())
                .context("No Git repository for commit argument")?;
            let commits = crate::git_links::GitLinks::new(Some(root.to_owned()));
            let target = commits
                .references(reference)
                .into_iter()
                .next()
                .with_context(|| format!("Could not resolve Git commit {reference}"))?
                .1;
            return Ok((Self::from_commit(&commits, target.as_str())?, None));
        }
        // A literal existing filename wins, including names containing colons.
        let (filename, line) = if resolve(reference).exists() {
            (reference, None)
        } else {
            split_line_reference(reference)
                .map_or((reference, None), |(path, line)| (path, Some(line)))
        };
        let path = resolve(filename);
        let mut document = if line.is_some() {
            Self::load_file(path, options)?
        } else {
            Self::load(path, options)?
        };
        if line.is_some() {
            if document.is_directory || document.is_build_view || document.movie || document.image.is_some() || document.hex.is_some() {
                bail!("Source line references require a text file");
            }
            document.show_source(options);
        }
        Ok((document, line))
    }

    pub fn load(path: PathBuf, options: mdcat::RenderOptions) -> Result<Self> {
        let mut document = Self::load_file(path, options)?;
        if document.is_directory || document.is_build_view || document.hex.is_some() {
            return Ok(document);
        }
        if mdcat::graphviz::is_dot_path(&document.path) {
            let svg = mdcat::graphviz::render_svg(&document.source)
                .with_context(|| format!("Failed to lay out {}", document.path.display()))?;
            let mut image = pulldown_cmark_mdcat::resources::SvgImage::from_data(svg.as_bytes())
                .with_context(|| format!("Failed to load diagram {}", document.path.display()))?;
            image.trim_horizontal_margins("graph0", 4.0);
            document.image = Some(crate::image_view::ImageSource::Svg(image));
        } else if mdcat::is_svg_path(&document.path) {
            let image =
                pulldown_cmark_mdcat::resources::SvgImage::from_data(document.source.as_bytes())
                    .with_context(|| format!("Failed to load SVG {}", document.path.display()))?;
            document.image = Some(crate::image_view::ImageSource::Svg(image));
        } else if mdcat::is_html_path(&document.path) {
            document.input = mdcat::html_input(&document.path, &document.source, options)?;
            document.language = None;
        } else if mdcat::tsv::is_tsv_path(&document.path) {
            document.language = None;
            document.input.clone_from(&document.source);
        }
        Ok(document)
    }

    /// Load the underlying file for source-line links and Git views.
    pub(crate) fn load_file(path: PathBuf, options: mdcat::RenderOptions) -> Result<Self> {
        // Resolve relative links from the displayed path, including symlink paths.
        let path = std::env::current_dir()?.join(path);
        let metadata = std::fs::metadata(&path)
            .with_context(|| format!("Could not open {}", path.display()))?;
        if metadata.is_dir() {
            if let Some(overview) = mdcat::build_view::render_overview(&path, false) {
                return Self::generated_markdown(path, overview, true, true);
            }
            return Self::load_directory(path);
        }
        if !metadata.is_file() {
            bail!("{} is not a regular file", path.display());
        }
        match Self::load_regular(path.clone(), options, &metadata) {
            Err(error) if mdcat::binary::fallback(&path, &error) => {
                let view = crate::hex_view::HexView::open(&path)?;
                let mut doc = Self::generated_markdown(path, String::new(), false, false)?;
                doc.hex = Some(Box::new(view));
                Ok(doc)
            }
            result => result,
        }
    }

    fn load_regular(path: PathBuf, options: mdcat::RenderOptions, metadata: &std::fs::Metadata) -> Result<Self> {
        // The model is reopened for tensor exploration. Retain its resolved
        // location rather than carrying launch-directory components into that view.
        let path = if mdcat::gguf_view::matches(&path) {
            path.canonicalize()
                .with_context(|| format!("Could not resolve model file {}", path.display()))?
        } else {
            path
        };
        if mdcat::parquet_view::matches(&path) {
            let view = mdcat::parquet_view::View::open(&path)?;
            let mut doc = Self::generated_markdown(path, String::new(), false, false)?;
            doc.parquet = Some(Box::new(view));
            return Ok(doc);
        }
        if crate::movie::matches(&path) {
            let mut document = Self::generated_markdown(path, String::new(), false, false)?;
            document.movie = true;
            return Ok(document);
        }
        if mdcat::is_image_path(&path) {
            let image = image::ImageReader::open(&path)
                .with_context(|| format!("Failed to open {}", path.display()))?
                .with_guessed_format()?
                .decode()
                .with_context(|| format!("Failed to decode image {}", path.display()))?;
            let environment =
                Environment::for_local_directory(&path.parent().context("Missing image parent")?)?;
            let project_root = path
                .ancestors()
                .skip(1)
                .find(|dir| dir.join(".git").exists())
                .map(PathBuf::from);
            return Ok(Self {
                path,
                title: None,
                source: String::new(),
                input: String::new(),
                unformatted_input: None,
                formatted_input: None,
                literal_source: false,
                web: None,
                blame: None,
                file_history: None,
                tensor: None,
                suspended_source: None,
                original_view: None,
                environment,
                language: None,
                json: None,
                diff: None,
                hex: None,
                parquet: None,
                disassembly: None,
                movie: false,
                image: Some(crate::image_view::ImageSource::Raster(image)),
                is_directory: false,
                is_build_view: false,
                directory_view: None,
                file_changes: None,
                commits: crate::git_links::GitLinks::new(project_root.clone()),
                project_root,
            });
        }
        let source = if mdcat::gguf_view::matches(&path) {
            mdcat::gguf_view::render(&path)?
        } else {
            if let Some(artifact) = mdcat::build_view::render_artifact(&path, None)? {
                return Self::generated_markdown(path, artifact.markdown, false, true);
            }
            mdcat::binary::read_text(&path)
                .with_context(|| format!("Failed to read {}", path.display()))?
        };
        if source.contains('\0') {
            bail!("{} contains binary data", path.display());
        }
        let mut document = Self::from_source(path, source, options)?;
        if !document.has_inline_model_metadata() {
            document.file_changes = crate::file_changes::FileChanges::new(
                &document.path,
                document.project_root.as_deref(),
                metadata,
                document.json.is_some(),
            );
        }
        Ok(document)
    }

    pub fn from_source(
        path: PathBuf,
        source: String,
        options: mdcat::RenderOptions,
    ) -> Result<Self> {
        Self::from_input(path, source, options, false)
    }

    pub fn from_stdin(
        directory: &Path,
        source: String,
        options: mdcat::RenderOptions,
    ) -> Result<Self> {
        Self::from_input(directory.join("stdin.md"), source, options, true)
    }

    fn from_input(
        mut path: PathBuf,
        mut source: String,
        options: mdcat::RenderOptions,
        detect_json: bool,
    ) -> Result<Self> {
        let mut extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let model_table = if mdcat::gguf_view::matches(&path) {
            let (overview, metadata) = source
                .split_once("\n## Metadata\n\n```json\n")
                .context("Missing model metadata")?;
            let table = overview;
            let metadata = metadata
                .strip_suffix("\n```\n")
                .context("Invalid model metadata")?;
            let table = table.to_owned();
            source = metadata.to_owned();
            Some(table)
        } else {
            None
        };
        let json = if model_table.is_some() {
            let mut json = crate::json_view::JsonView::parse_embedded(&source)
                .context("Invalid model metadata JSON")?;
            json.fold_all(true);
            json.select_row(0);
            json.toggle(0);
            Some(json)
        } else if detect_json {
            crate::json_view::JsonView::parse(&source)
                .or_else(|| crate::json_view::JsonView::parse_lines(&source))
        } else if matches!(extension.as_str(), "jsonl" | "ndjson") {
            crate::json_view::JsonView::parse_lines(&source)
        } else if extension == "json" {
            crate::json_view::JsonView::parse(&source)
        } else if matches!(extension.as_str(), "txt" | "log") {
            crate::json_view::JsonView::parse_embedded(&source)
        } else {
            None
        };
        if detect_json && json.is_some() {
            path.set_extension("json");
            extension = "json".to_owned();
        }
        let markdown =
            ["md", "markdown", "mdown", "mkd", "mkdn", "gguf", "ttt"].contains(&extension.as_str());
        let language = (!markdown).then(|| source_language(&extension).to_owned());
        let (body, frontmatter) = if markdown {
            pulldown_cmark_mdcat::split_frontmatter(&source)
        } else {
            (source.as_str(), None)
        };
        let mut input = if options.frontmatter && markdown {
            frontmatter
                .and_then(|(format, raw)| {
                    pulldown_cmark_mdcat::frontmatter_table_markdown(format, raw)
                })
                .map_or_else(|| body.to_owned(), |table| format!("{table}\n{body}"))
        } else {
            body.to_owned()
        };
        if let Some(width) = options.tabs {
            input = expand_tabs(&input, width).into_owned();
        }
        if let Some(table) = model_table {
            input = table;
        }
        let environment =
            Environment::for_local_directory(&path.parent().context("Missing parent")?)?;
        let project_root: Option<PathBuf> = path
            .ancestors()
            .skip(1)
            .find(|dir| dir.join(".git").exists())
            .map(PathBuf::from);
        let diff = if matches!(extension.as_str(), "diff" | "patch")
            && source.lines().any(|line| line.starts_with("diff --git "))
        {
            Some(crate::diff_view::DiffView::parse(&source))
        } else {
            None
        };
        let title = diff
            .as_ref()
            .and_then(|_| crate::git_links::commit_title(&source));
        let commits = crate::git_links::GitLinks::new(project_root.clone());
        commits.references(&source);
        let unformatted_input = if matches!(
            extension.as_str(),
            "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx"
        ) {
            crate::code_format::format(&source)
                .ok()
                .map(|formatted| std::mem::replace(&mut input, formatted))
        } else {
            None
        };
        Ok(Self {
            unformatted_input,
            formatted_input: None,
            literal_source: false,
            web: None,
            blame: None,
            file_history: None,
            tensor: None,
            suspended_source: None,
            original_view: None,
            commits,
            diff,
            hex: None,
            parquet: None,
            disassembly: None,
            movie: false,
            image: None,
            is_directory: false,
            is_build_view: false,
            directory_view: None,
            file_changes: None,
            title,
            project_root,
            language,
            json,
            path,
            source,
            input,
            environment,
        })
    }

    pub fn open_tensor(&self, index: usize, options: mdcat::RenderOptions) -> Result<Self> {
        let view = crate::tensor_view::TensorView::open(&self.path, index).with_context(|| {
            format!("Could not open tensor {index} from {}", self.path.display())
        })?;
        let mut document =
            Self::from_source(self.path.with_extension("txt"), String::new(), options)?;
        document.path = self.path.clone();
        document.title = Some(view.caption());
        document.language = None;
        document.tensor = Some(view);
        Ok(document)
    }

    pub fn open_embedded(&self, index: usize, options: mdcat::RenderOptions) -> Result<Self> {
        anyhow::ensure!(self.has_inline_model_metadata(), "Missing model overview");
        let entry = mdcat::gguf_view::ttt::embedded(&self.path, index)?;
        let binary = entry.text.is_none();
        let ext = if entry.name.ends_with(".json") {
            "json"
        } else {
            "txt"
        };
        let mut document = Self::from_source(
            self.path.with_extension(ext),
            entry.text.unwrap_or_default(),
            options,
        )?;
        if binary {
            let file = std::fs::File::open(&self.path)?;
            document.hex = Some(Box::new(crate::hex_view::HexView::range(
                file, entry.offset, entry.len,
            )?));
        }
        document.path = self.path.clone();
        let model = self.path.file_name().context("Missing model filename")?;
        document.title = Some(format!("{}/{}", model.to_string_lossy(), entry.name));
        Ok(document)
    }

    pub fn has_inline_model_metadata(&self) -> bool {
        self.json.is_some() && self.language.is_none() && mdcat::gguf_view::matches(&self.path)
    }

    pub fn is_tsv_table(&self) -> bool {
        !self.is_directory
            && !self.is_build_view
            && self.language.is_none()
            && mdcat::tsv::is_tsv_path(&self.path)
    }

    pub fn build_page(&self, target: &str) -> Option<mdcat::build_view::Page> {
        if !self.is_build_view {
            return None;
        }
        let url = self.environment.base_url.join(target).ok()?;
        mdcat::build_view::Page::from_fragment(url.fragment()?)
    }

    pub fn open_build_page(&self, target: &str, page: mdcat::build_view::Page) -> Result<Self> {
        let path = self.destination(target)?;
        if matches!(page, mdcat::build_view::Page::Files) {
            return Self::load_directory(path);
        }
        let artifact = mdcat::build_view::render_artifact(&path, Some(page))?
            .context("Build artifact is unavailable")?;
        let mut document = Self::generated_markdown(path, artifact.markdown, false, true)?;
        document.disassembly = artifact.disassembly;
        if matches!(page, mdcat::build_view::Page::Section(_)) {
            // Disassembly addresses can resemble Git commit IDs.
            document.commits = crate::git_links::GitLinks::new(None);
        }
        document.title = Some(format!(
            "./{}",
            artifact.title.replace(char::is_control, " ")
        ));
        Ok(document)
    }

    pub fn toggle_disassembly(&mut self, target: &str) -> bool {
        let changed = self
            .disassembly
            .as_mut()
            .is_some_and(|view| view.toggle(target, &mut self.input));
        if changed {
            self.source.clone_from(&self.input);
        }
        changed
    }

    pub fn has_disassembly(&self) -> bool {
        self.disassembly.is_some()
    }

    pub fn fit_disassembly(&mut self, columns: u16, content_width: u16) {
        if self
            .disassembly
            .as_mut()
            .is_some_and(|view| view.fit_width(columns, content_width, &mut self.input))
        {
            self.source.clone_from(&self.input);
        }
    }

    fn load_directory(path: PathBuf) -> Result<Self> {
        let mut entries = std::fs::read_dir(&path)
            .with_context(|| format!("Failed to read directory {}", path.display()))?
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by(|a, b| {
            let a_dir = a.path().is_dir();
            let b_dir = b.path().is_dir();
            b_dir
                .cmp(&a_dir)
                .then_with(|| a.file_name().cmp(&b.file_name()))
        });
        let mut input = String::new();
        for entry in entries {
            let entry_path = entry.path();
            let is_dir = entry_path.is_dir();
            let url = if is_dir {
                Url::from_directory_path(&entry_path)
            } else {
                Url::from_file_path(&entry_path)
            };
            let Ok(url) = url else { continue };
            let label = entry
                .file_name()
                .to_string_lossy()
                .chars()
                .map(|c| match c {
                    '\n' | '\r' | '\t' => " ".to_owned(),
                    '\\' | '[' | ']' => format!("\\{c}"),
                    c if c.is_control() => "�".to_owned(),
                    c => c.to_string(),
                })
                .collect::<String>();
            input.push_str(&format!(
                "- [{label}{}]({url})\n",
                if is_dir { "/" } else { "" }
            ));
        }
        if input.is_empty() {
            input.push_str("Empty directory.\n");
        }
        let mut document = Self::generated_markdown(path, input, true, false)?;
        document.directory_view = crate::directory_view::DirectoryView::load(&document.path).ok();
        Ok(document)
    }

    pub fn lines<'a>(&'a self, text: &'a ratatui::text::Text<'_>) -> &'a dyn crate::text_selection::Lines {
        match self.parquet.as_deref() {
            Some(view) => view,
            None => text,
        }
    }

    fn generated_markdown(
        path: PathBuf,
        input: String,
        is_directory: bool,
        is_build_view: bool,
    ) -> Result<Self> {
        let base = if is_directory {
            &path
        } else {
            path.parent().context("Missing parent")?
        };
        let environment = Environment::for_local_directory(&base)?;
        let project_root = path
            .ancestors()
            .find(|dir| dir.join(".git").exists())
            .map(PathBuf::from);
        Ok(Self::reader(
            path,
            input,
            environment,
            project_root,
            is_directory,
            is_build_view,
        ))
    }

    pub fn is_web(&self) -> bool {
        matches!(self.environment.base_url.scheme(), "http" | "https")
    }

    pub fn open_figure(&self, url: Url) -> Result<Self> {
        let image = crate::web_view::load_image(&self.environment.base_url, &url)?;
        let mut doc = Self::reader(
            PathBuf::from(url.as_str()),
            String::new(),
            Environment::for_localhost(url.clone())?,
            None,
            false,
            false,
        );
        doc.title = Some(url.to_string());
        doc.image = Some(image);
        Ok(doc)
    }

    pub fn load_web(url: Url, options: mdcat::RenderOptions) -> Result<Self> {
        let page = mdcat::resources::load_page(url, options)?;
        let title = page.url.to_string();
        let environment = Environment::for_localhost(page.url)?;
        let mut document =
            Self::reader(PathBuf::new(), page.input, environment, None, false, false);
        document.title = Some(title);
        document.web = Some(Box::new(crate::web_view::WebView::new(
            page.assets,
            page.article_view,
        )));
        document.source = page.source;
        Ok(document)
    }

    fn reader(
        path: PathBuf,
        input: String,
        environment: Environment,
        project_root: Option<PathBuf>,
        is_directory: bool,
        is_build_view: bool,
    ) -> Self {
        let commits = crate::git_links::GitLinks::new(project_root.clone());
        Self {
            unformatted_input: None,
            formatted_input: None,
            literal_source: false,
            web: None,
            blame: None,
            file_history: None,
            tensor: None,
            suspended_source: None,
            original_view: None,
            path,
            title: None,
            source: input.clone(),
            input,
            environment,
            language: None,
            json: None,
            diff: None,
            hex: None,
            parquet: None,
            disassembly: None,
            movie: false,
            image: None,
            is_directory,
            is_build_view,
            directory_view: None,
            file_changes: None,
            project_root,
            commits,
        }
    }

    pub fn open_directory_diff(&self) -> Result<Self> {
        let view = self
            .directory_view
            .as_ref()
            .context("No directory comparison")?;
        let heading = view.selected_directory_label();
        let title = heading.as_ref().map_or_else(
            || "Directory comparison".to_owned(),
            |path| format!("Directory comparison · {path}"),
        );
        let mut next = Self::from_source(
            self.path.join("directory comparison.diff"),
            view.comparison_patch()?,
            Default::default(),
        )?;
        next.title = Some(title);
        next.path = self
            .commits
            .root
            .as_ref()
            .unwrap_or(&self.path)
            .join(".git/directory comparison");
        let diff = next
            .diff
            .as_mut()
            .context("No changed files in comparison")?;
        diff.set_comparison_label("HEAD → working tree");
        if let Some(heading) = heading {
            diff.set_heading(heading);
        } else {
            diff.fold_all(false);
        }
        Ok(next)
    }

    pub fn open_history(&self) -> Result<Self> {
        let (root, path) = if self.is_directory {
            self.directory_view
                .as_ref()
                .and_then(crate::directory_view::DirectoryView::git_scope)
                .context("No Git repository for this directory")?
        } else {
            if self.movie || self.image.is_some() || self.hex.is_some() || !self.path.is_file() {
                bail!("History requires a tracked text file or a Git directory");
            }
            (
                self.commits
                    .root
                    .as_deref()
                    .context("No Git repository for this file")?,
                self.path.as_path(),
            )
        };
        let view = crate::history_view::HistoryView::load(root, path)?;
        let mut next = if self.is_directory {
            let mut next =
                Self::from_source(path.join("history.md"), String::new(), Default::default())?;
            next.path = path.to_owned();
            next.commits = crate::git_links::GitLinks::new(Some(root.to_owned()));
            next
        } else {
            Self::load_file(path.to_owned(), Default::default())?
        };
        next.title = Some(format!(
            "History: {}{}",
            path.file_name().unwrap_or_default().to_string_lossy(),
            if self.is_directory { "/" } else { "" }
        ));
        next.json = None;
        next.diff = None;
        next.file_history = Some(view);
        Ok(next)
    }

    pub fn open_history_diff(&self) -> Result<Self> {
        let view = self.file_history.as_ref().context("No history view")?;
        // This is a generated comparison, not the working file's contents.
        // Match commit views so source-only actions cannot blame the patch text.
        let root = self
            .commits
            .root
            .as_deref()
            .context("No Git repository for this history")?;
        let mut next = Self::from_source(
            root.join(".git/history comparison"),
            view.patch().to_owned(),
            Default::default(),
        )?;
        next.title = Some("History diff".into());
        next.environment = self.environment.clone();
        let mut diff = crate::diff_view::DiffView::parse(&next.source);
        diff.fold_all(false);
        next.diff = Some(diff);
        next.language = Some("diff".into());
        Ok(next)
    }

    pub fn open_blame(&self) -> Result<Self> {
        if self.is_directory || self.is_build_view || self.movie || self.image.is_some() || self.hex.is_some() || !self.path.is_file() {
            bail!("Git blame requires a tracked text file");
        }
        let root = self
            .commits
            .root
            .as_ref()
            .context("No Git repository for this file")?;
        let blame = crate::blame_view::BlameView::load(&self.path, root, &self.source)?;
        Ok(Self {
            path: self.path.clone(),
            title: Some(format!(
                "Blame: {}",
                self.path.file_name().unwrap_or_default().to_string_lossy()
            )),
            source: self.source.clone(),
            input: self.source.clone(),
            unformatted_input: None,
            formatted_input: None,
            literal_source: false,
            web: None,
            environment: self.environment.clone(),
            language: Some(self.language.clone().unwrap_or_else(|| "md".into())),
            json: None,
            diff: None,
            hex: None,
            parquet: None,
            disassembly: None,
            blame: Some(blame),
            file_history: None,
            tensor: None,
            suspended_source: None,
            original_view: None,
            movie: false,
            image: None,
            is_directory: false,
            is_build_view: false,
            directory_view: None,
            file_changes: None,
            project_root: self.project_root.clone(),
            commits: crate::git_links::GitLinks::new(Some(root.clone())),
        })
    }

    pub fn commit_link(&self, reference: &str) -> Option<Url> {
        self.commits
            .references(reference)
            .into_iter()
            .find(|(range, _)| range.start == 0 && range.end == reference.len())
            .map(|(_, url)| url)
    }

    pub fn can_open(&self, target: &str) -> bool {
        if mdcat::resources::web_url(target).is_some() {
            return true;
        }
        if self.is_web() {
            return false;
        }
        target
            .strip_prefix("mdcat-tensor:")
            .or_else(|| target.strip_prefix("mdcat-embedded:"))
            .is_some_and(|id| id.parse::<usize>().is_ok())
            && self.has_inline_model_metadata()
            || crate::table_diff::paths(target).is_some()
            || crate::git_links::commit_id(target).is_some() && self.commits.root.is_some()
            || self
                .disassembly
                .as_ref()
                .and_then(|view| view.label(target))
                .is_some()
            || self.destination(target).is_ok()
    }

    pub fn open_file_diff(&self, target: &str) -> Result<Self> {
        let (before, after) = crate::table_diff::paths(target).context("Invalid diff link")?;
        let compare = |full: bool| -> Result<String> {
            let mut command = std::process::Command::new("git");
            command.args([
                "--no-pager",
                "diff",
                "--no-index",
                "--no-ext-diff",
                "--text",
            ]);
            if full {
                command.arg("--unified=1000000000");
            }
            let output = command
                .arg("--")
                .arg(&before)
                .arg(&after)
                .output()
                .context("Failed to run git diff")?;
            if !matches!(output.status.code(), Some(0 | 1)) {
                bail!(
                    "Could not compare files: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        };
        let changed = compare(false)?;
        let full = if changed.is_empty() {
            let contents = std::fs::read(&before).context("Could not read identical files")?;
            let contents = String::from_utf8_lossy(&contents);
            let lines: Vec<_> = contents.lines().collect();
            let mut patch = format!(
                "diff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1,{} +1,{} @@\n",
                lines.len(),
                lines.len()
            );
            for line in lines {
                patch.push(' ');
                patch.push_str(line);
                patch.push('\n');
            }
            patch
        } else {
            compare(true)?
        };
        let source = if changed.is_empty() {
            "Files are identical".to_owned()
        } else {
            changed
        };
        let mut next = Self::load_file(before.clone(), Default::default())?;
        let label = format!("{} → {}", before.display(), after.display());
        next.title = Some(format!("Diff: {label}"));
        next.source = source.clone();
        next.input = source.clone();
        let mut diff = crate::diff_view::DiffView::parse(&source);
        diff.set_comparison_label(&label);
        diff.fold_all(false);
        diff.set_file_variants(source, full);
        next.diff = Some(diff);
        next.language = Some("diff".into());
        next.json = None;
        Ok(next)
    }

    pub fn open_commit(&self, target: &str) -> Result<Self> {
        Self::from_commit(&self.commits, target)
    }

    fn from_commit(commits: &crate::git_links::GitLinks, target: &str) -> Result<Self> {
        let (root, source) = commits.show(target)?;
        let id = crate::git_links::commit_id(target).context("Invalid Git commit")?;
        Ok(Self {
            path: root.join(format!(".git/commit {}", &id[..12])),
            title: crate::git_links::commit_title(&source),
            input: source.clone(),
            unformatted_input: None,
            formatted_input: None,
            literal_source: false,
            web: None,
            blame: None,
            file_history: None,
            tensor: None,
            suspended_source: None,
            original_view: None,
            diff: Some(crate::diff_view::DiffView::parse(&source)),
            hex: None,
            parquet: None,
            disassembly: None,
            movie: false,
            image: None,
            is_directory: false,
            is_build_view: false,
            directory_view: None,
            file_changes: None,
            source,
            environment: Environment::for_local_directory(&root)?,
            language: Some("diff".into()),
            json: None,
            project_root: Some(root.clone()),
            commits: crate::git_links::GitLinks::new(Some(root)),
        })
    }

    /// Recognize existing local file paths written as inline code in project reports.
    /// Document-relative paths take precedence over repository-relative references.
    pub fn code_link(&self, reference: &str) -> Option<Url> {
        if self.is_web() {
            return None;
        }
        let (filename, fragment) = reference
            .split_once('#')
            .map_or((reference, None), |(path, fragment)| (path, Some(fragment)));
        let (filename, line) = if fragment.is_none() {
            split_line_reference(filename)
                .map_or((filename, None), |(path, line)| (path, Some(line)))
        } else {
            (filename, None)
        };
        if filename.is_empty() {
            return None;
        }
        let relative = self.path.parent()?.join(filename);
        let path = if relative.is_file() {
            relative
        } else {
            self.project_root.as_ref()?.join(filename)
        };
        if !path.is_file() {
            return None;
        }
        let mut url = Url::from_file_path(path).ok()?;
        if let Some(line) = line {
            url.set_fragment(Some(&format!("L{line}")));
        } else {
            url.set_fragment(fragment);
        }
        self.destination(url.as_str()).ok()?;
        Some(url)
    }

    pub fn line_link(&self, reference: &str) -> Option<Url> {
        let (path, line) = split_line_reference(reference)?;
        if let Some(url) = self.code_link(reference) {
            return Some(url);
        }
        let mut url = self.environment.base_url.join(path).ok()?;
        if url.scheme() != "file" {
            return None;
        }
        url.set_fragment(Some(&format!("L{line}")));
        Some(url)
    }

    pub fn show_source(&mut self, options: mdcat::RenderOptions) {
        self.literal_source = true;
        self.json = None;
        self.diff = None;
        if self.language.is_none() {
            let language = if self.is_tsv_table() {
                ""
            } else if mdcat::is_html_path(&self.path) {
                "html"
            } else {
                "md"
            };
            self.language = Some(language.into());
            self.input = options.tabs.map_or_else(
                || self.source.clone(),
                |width| expand_tabs(&self.source, width).into_owned(),
            );
        }
    }

    pub(crate) fn shows_working_tree_status(&self) -> bool {
        self.project_root.is_some()
            && self.file_changes.is_some()
            // Converted HTML rows do not correspond to lines in the source.
            && (self.literal_source || !mdcat::is_html_path(&self.path))
            && self.language.as_deref() != Some("mermaid")
            && self.diff.is_none()
            && self.blame.is_none()
            && self.file_history.is_none()
            && self.tensor.is_none()
            && self.image.is_none()
    }

    pub(crate) fn reload_changed_file(
        &self,
        options: mdcat::RenderOptions,
    ) -> Result<Option<Self>> {
        if !self
            .file_changes
            .as_ref()
            .is_some_and(|file| file.changed_on_disk(&self.path))
        {
            return Ok(None);
        }
        let mut next = if self.literal_source {
            let mut next = Self::load_file(self.path.clone(), options)?;
            next.show_source(options);
            next
        } else {
            Self::load(self.path.clone(), options)?
        };
        if self.is_formatted() != next.is_formatted() && next.can_format() {
            let _ = next.toggle_formatting();
        }
        if let (Some(previous), Some(reloaded)) = (&self.json, &mut next.json) {
            reloaded.select_row(previous.cursor);
        }
        Ok(Some(next))
    }

    pub fn can_format(&self) -> bool {
        self.language.is_some()
            && self.json.is_none()
            && self.diff.is_none()
            && self.blame.is_none()
            && self.file_history.is_none()
            && self.image.is_none()
            && !self.is_directory
            && crate::code_format::supports(&self.path)
    }

    pub fn is_formatted(&self) -> bool {
        self.unformatted_input.is_some()
    }

    pub(crate) fn poll_file_changes(
        &mut self,
        worker: &mut crate::file_changes::Worker,
    ) -> bool {
        let formatted = if self.is_formatted() {
            Some(self.input.as_str())
        } else {
            self.formatted_input.as_deref()
        };
        if let Some(changes) = &mut self.file_changes {
            worker.poll(changes, formatted)
        } else {
            worker.leave();
            false
        }
    }

    /// Toggle a formatted presentation without changing the source or file.
    pub fn toggle_formatting(&mut self) -> Result<bool> {
        if let Some(input) = self.unformatted_input.take() {
            self.formatted_input = Some(std::mem::replace(&mut self.input, input));
            return Ok(false);
        }
        if !self.can_format() {
            bail!("Formatting is available for C/C++, GLSL, HLSL, and Metal source files");
        }
        let formatted = match self.formatted_input.take() {
            Some(input) => input,
            None => crate::code_format::format(&self.source)?,
        };
        self.unformatted_input = Some(std::mem::replace(&mut self.input, formatted));
        Ok(true)
    }

    /// Find existing path arguments in commands without interpreting or running the command.
    /// Returned ranges refer to the original text, excluding surrounding quotes/punctuation.
    pub fn file_references(&self, text: &str) -> Vec<(std::ops::Range<usize>, Url)> {
        let mut references = Vec::new();
        let mut cursor = 0;
        while cursor < text.len() {
            let c = text[cursor..].chars().next().unwrap();
            if c.is_whitespace() {
                cursor += c.len_utf8();
                continue;
            }
            let quoted = matches!(c, '\'' | '"');
            let start = cursor + if quoted { c.len_utf8() } else { 0 };
            let end = text[start..]
                .char_indices()
                .find(|(_, next)| {
                    if quoted {
                        *next == c || *next == '\n'
                    } else {
                        next.is_whitespace()
                    }
                })
                .map_or(text.len(), |(offset, _)| start + offset);
            cursor = end;
            if cursor < text.len() {
                cursor += text[cursor..].chars().next().unwrap().len_utf8();
            }
            let raw = &text[start..end];
            let value = raw
                .trim_start_matches(['`', '(', '[', '{'])
                .trim_end_matches(['`', ')', ']', '}', ',', ';', '.']);
            let Some(offset) = raw.find(value) else {
                continue;
            };
            if value.is_empty()
                || value.starts_with('-')
                || (!value.contains('/') && std::path::Path::new(value).extension().is_none())
            {
                continue;
            }
            if let Some(url) = self.code_link(value) {
                references.push((start + offset..start + offset + value.len(), url));
            }
        }
        references
    }

    pub fn destination(&self, target: &str) -> Result<PathBuf> {
        if self.is_web() {
            bail!("Web pages cannot open local files");
        }
        let mut url = self.environment.base_url.join(target)?;
        if url.scheme() != "file" {
            bail!("Only local file links can be opened in this viewer");
        }
        if let Some(host) = url.host_str() {
            if host != "localhost" && !host.eq_ignore_ascii_case(&self.environment.hostname) {
                bail!("Cannot open a file on another host: {host}");
            }
            url.set_host(Some("localhost"))
                .map_err(|_| anyhow::anyhow!("Invalid file URL"))?;
        }
        if url.query().is_some() {
            bail!("File links with query parameters are not supported");
        }
        let path = url
            .to_file_path()
            .map_err(|_| anyhow::anyhow!("Invalid file URL"))?;
        Ok(path)
    }

    pub fn link_label(&self, target: &str) -> Result<String> {
        if mdcat::resources::web_url(target).is_some() {
            return Ok(target.to_owned());
        }
        if let Some(signature) = self
            .disassembly
            .as_ref()
            .and_then(|view| view.label(target))
        {
            return Ok(signature.to_owned());
        }
        if let Some(index) = target.strip_prefix("mdcat-tensor:") {
            return Ok(format!("Tensor {index}"));
        }
        if let Some(index) = target.strip_prefix("mdcat-embedded:") {
            return Ok(format!("Embedded file {index}"));
        }
        if let Some((before, after)) = crate::table_diff::paths(target) {
            return Ok(format!("Diff: {} → {}", before.display(), after.display()));
        }
        if let Some(id) = crate::git_links::commit_id(target) {
            return Ok(format!("commit {}", &id[..12]));
        }
        let path = self.destination(target)?;
        let base = self.project_root.as_deref().or_else(|| self.path.parent());
        let relative = base.and_then(|base| path.strip_prefix(base).ok());
        let mut label = relative.map_or_else(
            || path.display().to_string(),
            |path| format!("./{}", path.display()),
        );
        if let Some(fragment) = Url::parse(target)?
            .fragment()
            .filter(|fragment| !fragment.is_empty())
        {
            if let Some(line) = source_line(fragment) {
                label.push_str(&format!(":{line}"));
            }
        }
        Ok(label)
    }

    pub fn file_url(&self) -> Result<Url> {
        if self.is_web() {
            return Ok(self.environment.base_url.clone());
        }
        Url::from_file_path(&self.path).map_err(|_| anyhow::anyhow!("Invalid document path"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_directory_and_extensionless_artifact_open_build_views() {
        let temp = tempfile::tempdir().unwrap();
        let build = temp.path().canonicalize().unwrap();
        let meson = build.join("meson-info");
        std::fs::create_dir(&meson).unwrap();
        std::fs::write(meson.join("meson-info.json"), "{}").unwrap();
        let options = mdcat::RenderOptions::default();
        assert!(
            !Document::load(build.clone(), options)
                .unwrap()
                .is_build_view
        );

        let executable = build.join("runner");
        let header = [0xfeed_facf_u32, 0x0100_000c, 0, 2, 0, 0, 0, 0];
        std::fs::write(
            &executable,
            header
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&executable)
            .unwrap()
            .set_len(1_234_567)
            .unwrap();
        std::fs::write(build.join("build.ninja"), "").unwrap();
        std::fs::write(
            build.join(".ninja_log"),
            "# ninja log v7\n3\t12348\t1\trunner\tabc\n",
        )
        .unwrap();
        std::fs::write(
            meson.join("intro-targets.json"),
            r#"[{"name":"runner","type":"executable","filename":["runner"],"target_sources":[{"linker":["clang"],"parameters":["-licucore"]}]}]"#,
        )
        .unwrap();

        let overview = Document::load(build.clone(), options).unwrap();
        assert!(overview.is_build_view && overview.is_directory);
        assert!(overview.input.starts_with("[Files]"));
        let (_, cli_input) = mdcat::read_input(build.to_str().unwrap()).unwrap();
        assert!(cli_input.starts_with("# Meson build\n\n"));
        assert!(overview.input.contains("## Targets"));
        assert!(overview.input.contains("[runner]"));
        assert!(overview.input.contains("Size (kB)"));
        assert!(overview.input.contains(r"| 1,235 | [12\,345]"));
        let mut files = Url::from_directory_path(&build).unwrap();
        files.set_fragment(Some("mdcat-build-files"));
        let listing = overview
            .open_build_page(files.as_str(), overview.build_page(files.as_str()).unwrap())
            .unwrap();
        assert!(listing.is_directory && !listing.is_build_view);
        assert!(listing.input.contains("[runner]"));

        let artifact = Document::load(executable.clone(), options).unwrap();
        assert!(artifact.is_build_view && !artifact.is_directory);
        assert!(artifact
            .input
            .starts_with("Mach-O executable · ARM64 · 1,235 kB"));
        let (_, cli_input) = mdcat::read_input(executable.to_str().unwrap()).unwrap();
        assert!(cli_input.starts_with("# runner\n\nMach-O executable"));
        assert!(artifact
            .input
            .contains(r"Recorded build time: [12\,345 ms]"));
        assert!(artifact
            .input
            .contains("```mdcat-wrap\nclang -licucore\n```"));
        assert!(artifact.input.contains("[Build overview]"));
        let mut symbols = Url::from_file_path(executable).unwrap();
        symbols.set_fragment(Some("mdcat-build-symbols"));
        let symbols = artifact
            .open_build_page(
                symbols.as_str(),
                artifact.build_page(symbols.as_str()).unwrap(),
            )
            .unwrap();
        assert!(symbols.input.contains("No symbols recorded."));
        assert!(symbols.input.starts_with("Mach-O executable"));
        assert_eq!(symbols.title.as_deref(), Some("./runner symbols"));
    }

    #[test]
    fn build_timing_links_open_saved_compiler_reports_and_fall_back_to_ninja() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("meson-info")).unwrap();
        std::fs::write(root.join("meson-info/meson-info.json"), "{}").unwrap();
        std::fs::write(root.join("build.ninja"), "").unwrap();
        std::fs::write(root.join("source.cpp"), "").unwrap();
        let commands = serde_json::json!([{
            "directory": root,
            "file": "source.cpp",
            "output": "main.cpp.o",
            "arguments": ["g++", "-fdiagnostics-add-output=sarif:version=2.1,file=timing.sarif", "-c", "source.cpp", "-o", "main.cpp.o"]
        }]);
        std::fs::write(root.join("compile_commands.json"), commands.to_string()).unwrap();
        let report = root.join("timing.sarif");
        std::fs::write(&report, r#"{"runs":[{"invocations":[{"executionSuccessful":true,"properties":{"gcc/timeReport":{"timevars":[
            {"name":"phase parsing","elapsed":{"wall":1.25}},
            {"name":"symout","elapsed":{"wall":0.009}},
            {"name":"template instantiation","elapsed":{"wall":0.54}},
            {"name":"TOTAL","elapsed":{"wall":2.51}}
        ]}}}]}]}"#).unwrap();

        let overview = Document::load(root.clone(), Default::default()).unwrap();
        assert!(overview
            .input
            .contains("| Object (kB) | Code (kB) | Debug (kB) | Inputs |"));
        assert!(overview.input.contains("[Report]"));
        let mut target = Url::from_file_path(root.join("main.cpp.o")).unwrap();
        target.set_fragment(Some("mdcat-build-timing"));
        let page = overview.build_page(target.as_str()).unwrap();
        let detail = overview.open_build_page(target.as_str(), page).unwrap();
        assert_eq!(detail.title.as_deref(), Some("./main.cpp.o timing"));
        assert!(detail.input.contains("Compiler wall time: 2,510 ms"));
        assert!(detail.input.contains("| parsing | 1,250 |"));
        assert!(detail
            .input
            .contains("| template instantiation | 540 |\n| symout | 9 |"));

        std::fs::write(&report, "partial JSON").unwrap();
        std::fs::write(
            root.join(".ninja_log"),
            "# ninja log v7\n2\t3002\t1\tmain.cpp.o\tabc\n",
        )
        .unwrap();
        let detail = overview.open_build_page(target.as_str(), page).unwrap();
        assert!(detail.input.contains("Ninja command wall time: 3,000 ms"));
        assert!(detail
            .input
            .contains("No saved GCC compiler timing report available."));
    }

    #[test]
    fn json_lines_files_fold_records_and_keep_invalid_input_as_source() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for extension in ["jsonl", "NDJSON"] {
            let path = dir.path().join(format!("passages.{extension}"));
            let source = "{\"name\":\"first\"}\n{\"name\":\"second\"}\n";
            std::fs::write(&path, source)?;
            let doc = Document::load(path.clone(), Default::default())?;
            assert_eq!(doc.path, path);
            assert_eq!(doc.language.as_deref(), Some("json"));
            let mut view = doc.json.unwrap();
            assert_eq!(view.row_count(), 2);
            assert!(view.toggle(0));
            assert_eq!(view.row_count(), 4);

            let invalid = "{}\n{\"name\":";
            std::fs::write(&path, invalid)?;
            let doc = Document::load(path, Default::default())?;
            assert!(doc.json.is_none());
            assert_eq!(doc.input, invalid);
            assert_eq!(doc.language.as_deref(), Some("json"));
        }
        Ok(())
    }

    #[test]
    fn stdin_detects_json_and_json_lines_and_falls_back_to_markdown() {
        let dir = tempfile::tempdir().unwrap();
        for source in [
            "  {\n  \"items\": [1, 2]\n}\n",
            " [1, 2]\n",
            "42\n",
            "{\"key\":\"frontend/1#1803\"}\n{\"key\":\"frontend/1#1804\"}\n",
        ] {
            let document =
                Document::from_stdin(dir.path(), source.into(), Default::default()).unwrap();
            assert!(document.json.is_some(), "{source:?}");
            assert_eq!(document.language.as_deref(), Some("json"));
            assert_eq!(document.path, dir.path().join("stdin.json"));
            assert_eq!(document.source, source);
        }
        for source in [
            "# Markdown\n",
            "{\"items\":",
            "{}\n{\"items\":\n",
            "{}\n# Markdown\n",
            "{} []\n",
            "{} trailing text",
        ] {
            let document =
                Document::from_stdin(dir.path(), source.into(), Default::default()).unwrap();
            assert!(document.json.is_none(), "{source:?}");
            assert!(document.language.is_none());
            assert_eq!(document.path, dir.path().join("stdin.md"));
            assert_eq!(document.input, source);
        }
    }

    #[test]
    fn ttt_opens_scalar_json_and_binary_entries() -> Result<()> {
        let path = PathBuf::from("tests/fixtures/m4-scalar.TTT");
        let doc = Document::load(path.clone(), Default::default())?;
        assert!(doc.has_inline_model_metadata());
        assert_eq!(doc.json.as_ref().unwrap().row_count(), 1);
        assert!(doc.can_open("mdcat-tensor:0"));
        assert!(doc.can_open("mdcat-embedded:0"));
        let scalar = doc.open_tensor(0, Default::default())?.tensor.unwrap();
        assert!(scalar.data.shape.is_empty());
        assert_eq!(scalar.data.value(0)?, "42");
        let config = doc.open_embedded(0, Default::default())?;
        assert_eq!(config.title.as_deref(), Some("m4-scalar.TTT/config.json"));
        assert_eq!(config.source, r#"{"ok":true}"#);
        assert!(config.json.is_some() && !config.has_inline_model_metadata());
        assert!(doc.open_embedded(1, Default::default()).is_err());

        let dir = tempfile::tempdir()?;
        let binary = dir.path().join("binary.ttt");
        let mut bytes = std::fs::read(path)?;
        bytes[160] = 0xff;
        std::fs::write(&binary, bytes)?;
        let doc = Document::load(binary, Default::default())?;
        let embedded = doc.open_embedded(0, Default::default())?;
        assert_eq!(embedded.title.as_deref(), Some("binary.ttt/config.json"));
        let mut hex = embedded.hex.unwrap();
        assert_eq!(hex.position(), "0x0 / 11 B");
        assert!(hex.render(false, true)?.lines[1].to_string().starts_with("00000000  FF 22"));
        Ok(())
    }

    #[test]
    fn ttt_qx3_statistics_cover_the_whole_tensor() -> Result<()> {
        use crate::tensor_stats::{Axis, Statistics, Target};
        let doc = Document::load("tests/fixtures/m4-datatypes.ttt".into(), Default::default())?;
        let tensor = doc.open_tensor(41, Default::default())?.tensor.unwrap();
        assert_eq!(tensor.data.kind, "qx3_1_128");
        let target = Target {
            axis: Axis::Tensor { planes: 1 },
            plane: 0,
            quantized: false,
            normalization: Default::default(),
            rows: 2,
            columns: 256,
        };
        let stats = Statistics::calculate(target, &tensor.data, &false.into())?.unwrap();
        assert_eq!(stats.values.count, 512);
        assert!(stats.values.minimum < -3.0 && stats.values.maximum > 3.0);
        Ok(())
    }

    #[test]
    fn gguf_tensor_open_retains_resolved_model_path() {
        let (dir, path) = crate::tensor_view::tests::fixture();
        let launch = dir.path().join("repos/project");
        std::fs::create_dir_all(&launch).unwrap();
        let (document, _) =
            Document::load_argument_at("../../tensor.gguf", Default::default(), &launch).unwrap();
        assert_eq!(document.path, path.canonicalize().unwrap());
        let explorer = document.open_tensor(0, Default::default()).unwrap();
        assert_eq!(
            explorer.tensor.as_ref().unwrap().data.value(0).unwrap(),
            "0"
        );
        drop(explorer);
        std::fs::remove_file(&path).unwrap();
        let error = match document.open_tensor(0, Default::default()) {
            Ok(_) => panic!("Deleted model unexpectedly reopened"),
            Err(error) => format!("{error:#}"),
        };
        assert!(error.contains("tensor 0"));
        assert!(error.contains("tensor.gguf"));
    }

    #[test]
    fn gguf_metadata_is_collapsed_inline_above_table() {
        let dir = tempfile::tempdir().unwrap();
        let source = "| Tensor | Shape |\n| --- | ---: |\n| weights | 4 × 32 |\n\n## Metadata\n\n```json\n{\"general.name\": \"Example\", \"tokens\": [1, 2]}\n```\n";
        let mut doc = Document::from_source(
            dir.path().join("model.gguf"),
            source.into(),
            Default::default(),
        )
        .unwrap();
        assert!(doc.input.starts_with("| Tensor"));
        assert!(doc.has_inline_model_metadata());
        let json = doc.json.as_mut().unwrap();
        assert_eq!(json.row_count(), 1);
        assert!(json.toggle(0));
        assert!(json.row_count() > 2);
    }

    #[test]
    fn viewer_arguments_open_commits_with_existing_paths_taking_precedence() {
        let (dir, id) = crate::git_links::tests::repository();
        let nested = dir.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        for directory in [dir.path(), nested.as_path()] {
            for hash in [&id[..7], id.as_str()] {
                let (document, line) =
                    Document::load_argument_at(hash, Default::default(), directory).unwrap();
                assert!(document.diff.is_some());
                assert!(document.source.starts_with(&format!("commit {id}")));
                assert!(document.source.contains("-before\n+after"));
                assert!(line.is_none());
            }
        }
        assert!(Document::load_argument_at("0000000", Default::default(), dir.path()).is_err());
        std::fs::write(dir.path().join(&id[..7]), "literal file\n").unwrap();
        let (document, _) =
            Document::load_argument_at(&id[..7], Default::default(), dir.path()).unwrap();
        assert_eq!(document.source, "literal file\n");
        assert!(document.diff.is_none());
    }

    #[test]
    fn pasted_home_paths_open_files_and_line_references() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("models")).unwrap();
        let path = home.path().join("models/chat_template.jinja");
        std::fs::write(&path, "first\nsecond\n").unwrap();
        for (reference, expected_line) in [
            ("~/models/chat_template.jinja", None),
            ("~/models/chat_template.jinja:2", Some(2)),
        ] {
            let (document, line) = Document::load_argument_with_home(
                reference,
                Default::default(),
                cwd.path(),
                Some(home.path()),
            )
            .unwrap();
            assert_eq!(document.path, path);
            assert_eq!(line, expected_line);
        }
        let (document, _) = Document::load_argument_with_home(
            "~",
            Default::default(),
            cwd.path(),
            Some(home.path()),
        )
        .unwrap();
        assert!(document.is_directory);
    }

    #[test]
    fn missing_pasted_path_reports_original_reference() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.txt");
        let reference = path.to_str().unwrap();
        let error = match Document::load_pasted_argument(reference, Default::default()) {
            Ok(_) => panic!("missing file unexpectedly opened"),
            Err(error) => error,
        };
        assert_eq!(
            error.to_string(),
            format!("No such file or directory: {reference}")
        );
    }

    #[test]
    fn standalone_svg_keeps_the_view_box_and_supports_source_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sun.SVG");
        let source = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="-20 -20 40 40">
<circle r="10" fill="red"/>
</svg>"#;
        std::fs::write(&path, source).unwrap();
        let document = Document::load(path.clone(), Default::default()).unwrap();
        let Some(crate::image_view::ImageSource::Svg(svg)) = document.image else {
            panic!("expected SVG image");
        };
        assert_eq!(svg.dimensions(), (40.0, 40.0));
        let (document, line) =
            Document::load_argument(&format!("{}:2", path.display()), Default::default()).unwrap();
        assert_eq!(line, Some(2));
        assert!(document.image.is_none());
        assert_eq!(document.language.as_deref(), Some("xml"));
        assert_eq!(document.input, source);
    }

    #[test]
    fn html_reader_preserves_links_and_original_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.HTM");
        let source = r#"<h1>Light &amp; Shadow</h1>
<a href="sun.svg">Sun</a><script>hidden()</script>"#;
        std::fs::write(&path, source).unwrap();
        let mut document = Document::load(path, Default::default()).unwrap();
        assert!(document.language.is_none());
        assert!(document.input.starts_with("# Light"), "{}", document.input);
        assert!(document.input.contains("[Sun](sun.svg)"));
        assert!(!document.input.contains("hidden"));
        document.show_source(Default::default());
        assert_eq!(document.input, source);
        assert_eq!(document.language.as_deref(), Some("html"));
    }

    #[test]
    fn viewer_opens_graphviz_diagram_and_its_source_at_a_line_reference() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("build.gv");
        let source = r#"digraph {
  subgraph cluster_build {
    build [shape=box, style=filled, fillcolor=red, label=<<B>Build</B>>]
  }
  build -> test
}
"#;
        std::fs::write(&path, source).unwrap();
        let (document, line) =
            Document::load_argument(path.to_str().unwrap(), Default::default()).unwrap();
        assert!(line.is_none());
        let Some(crate::image_view::ImageSource::Svg(svg)) = document.image else {
            panic!("expected SVG diagram");
        };
        use pulldown_cmark_mdcat::terminal::PixelSize;
        let (width, height) = svg.dimensions();
        let image = svg
            .render_region(
                1.0,
                PixelSize { x: 0, y: 0 },
                PixelSize {
                    x: width.ceil() as u32,
                    y: height.ceil() as u32,
                },
            )
            .unwrap()
            .into_rgb8();
        assert!(image.pixels().any(|pixel| pixel.0 == [255, 0, 0]));

        let (document, line) =
            Document::load_argument(&format!("{}:2", path.display()), Default::default()).unwrap();
        assert_eq!(line, Some(2));
        assert!(document.image.is_none());
        assert_eq!(document.language.as_deref(), Some("dot"));
        assert_eq!(document.input, source);
    }

    #[test]
    fn viewer_arguments_open_original_source_at_attached_line_numbers() {
        let dir = tempfile::tempdir().unwrap();
        for (name, source) in [
            ("options.mm", "// first\nvoid main() {}\n"),
            ("report.md", "---\nkey: value\n---\n# Heading\n"),
            ("data.json", "{\n\"nested\": {\"value\": 1}\n}\n"),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, source).unwrap();
            let (document, line) =
                Document::load_argument(&format!("{}:2", path.display()), Default::default())
                    .unwrap();
            assert_eq!(line, Some(2));
            assert_eq!(document.path, path);
            assert_eq!(document.input, source);
            assert!(document.json.is_none());
            assert!(document.language.is_some());
            for invalid in ["0", "-2", "999999999999999999999999999"] {
                assert!(Document::load_argument(
                    &format!("{}:{invalid}", path.display()),
                    Default::default(),
                )
                .is_err());
            }
        }
        #[cfg(not(windows))]
        {
            // Existing colon-containing names keep their literal meaning.
            let path = dir.path().join("literal:22");
            std::fs::write(&path, "literal file\n").unwrap();
            let (document, line) =
                Document::load_argument(path.to_str().unwrap(), Default::default()).unwrap();
            assert_eq!(document.path, path);
            assert_eq!(line, None);
        }
        assert!(Document::load_argument(
            &format!("{}:2", dir.path().display()),
            Default::default(),
        )
        .is_err());
    }

    #[test]
    fn attached_line_numbers_resolve_to_file_and_source_fragment() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("report.md");
        std::fs::write(&report, "report").unwrap();
        let file = dir.path().join("emitted.glsl");
        std::fs::write(&file, "void main() {}\n").unwrap();
        let doc = Document::load(report, Default::default()).unwrap();
        let url = doc.code_link("emitted.glsl:172").unwrap();
        assert_eq!(doc.destination(url.as_str()).unwrap(), file);
        assert_eq!(url.fragment(), Some("L172"));
        assert_eq!(doc.link_label(url.as_str()).unwrap(), "./emitted.glsl:172");
        let command = "cat emitted.glsl:172";
        let references = doc.file_references(command);
        assert_eq!(&command[references[0].0.clone()], "emitted.glsl:172");
        assert_eq!(references[0].1, url);
        for invalid in [
            "emitted.glsl:0",
            "emitted.glsl:-2",
            "emitted.glsl:99999999999999999999999999",
            "#heading:12",
        ] {
            assert!(split_line_reference(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn command_arguments_find_existing_paths_and_preserve_their_ranges() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::create_dir_all(dir.path().join("scratch/ada")).unwrap();
        let report = dir.path().join("report.md");
        std::fs::write(&report, "report").unwrap();
        std::fs::write(dir.path().join("scratch/ada/measure.py"), "print(42)").unwrap();
        std::fs::write(dir.path().join("a file.py"), "pass").unwrap();
        let doc = Document::load(report, Default::default()).unwrap();
        for command in [
            "python3 -B scratch/ada/measure.py",
            "python3 -B ./scratch/ada/measure.py",
            "python3 -B 'a file.py'",
            "python3 -B \"a file.py\"",
        ] {
            let references = doc.file_references(command);
            assert_eq!(references.len(), 1, "{command}");
            let (range, url) = &references[0];
            let argument = &command[range.clone()];
            assert!(argument.ends_with(".py"));
            assert!(!argument.starts_with("python"));
            assert!(doc.destination(url.as_str()).unwrap().is_file());
        }
        assert!(doc
            .file_references("python3 -B missing.py --version")
            .is_empty());
    }

    #[test]
    fn line_argument_preserves_automatic_formatting() {
        let dir = tempfile::tempdir().unwrap();
        let source = "void first(){int x=1;}\nvoid second(){}\n";
        let Ok(expected) = crate::code_format::format(source) else {
            return;
        };
        std::fs::write(dir.path().join("example.cpp"), source).unwrap();
        let (document, line) =
            Document::load_argument_at("example.cpp:2", Default::default(), dir.path()).unwrap();
        assert_eq!(line, Some(2));
        assert!(document.is_formatted());
        assert_eq!(document.input, expected);
        assert_eq!(document.source, source);
    }

    #[test]
    fn text_and_source_files_preserve_content_and_binary_files_use_hex() {
        let dir = tempfile::tempdir().unwrap();
        for extension in ["txt", "json", "c", "cpp", "h", "py", "sh"] {
            let path = dir.path().join(format!("example.{extension}"));
            let source = "---\n# literal text, not a heading\n[also not a link](other.md)\n```\n";
            std::fs::write(&path, source).unwrap();
            let doc = Document::load(
                path.clone(),
                mdcat::RenderOptions {
                    frontmatter: true,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(doc.source, source);
            assert_eq!(
                doc.unformatted_input.as_deref().unwrap_or(&doc.input),
                source
            );
            assert!(doc.language.is_some());
            assert_eq!(
                doc.destination(Url::from_file_path(&path).unwrap().as_str())
                    .unwrap(),
                path
            );
        }
        let path = dir.path().join("binary.dat");
        std::fs::write(&path, b"abc\0xyz").unwrap();
        assert!(Document::load(path, Default::default()).unwrap().hex.is_some());
        for name in ["no_extension", "unknown.bin", "wrong.json", "data.tsv", "data.dot", "wrong.png", "wrong.parquet"] {
            let path = dir.path().join(name);
            std::fs::write(&path, [0xff, 0xfe]).unwrap();
            assert!(Document::load(path, Default::default()).unwrap().hex.is_some(), "{name}");
        }
        let path = dir.path().join("text.bin");
        std::fs::write(&path,"hello 界").unwrap();
        assert!(Document::load(path, Default::default()).unwrap().hex.is_none());
    }

    #[test]
    fn reloading_a_changed_json_file_preserves_its_source_view() {
        let (dir, _) = crate::git_links::tests::repository();
        let path = dir.path().join("example.json");
        let options = mdcat::RenderOptions::default();
        std::fs::write(&path, "{\"a\": 1}\n").unwrap();
        let mut document = Document::load(path.clone(), options).unwrap();
        assert!(document.json.is_some());
        document.show_source(options);
        assert!(document.reload_changed_file(options).unwrap().is_none());

        let source = "{\"a\": 1234}\n";
        std::fs::write(&path, source).unwrap();
        let document = document.reload_changed_file(options).unwrap().unwrap();
        assert_eq!(document.source, source);
        assert_eq!(document.input, source);
        assert!(document.json.is_none());
        assert!(document.shows_working_tree_status());
        assert!(document.reload_changed_file(options).unwrap().is_none());
    }

    #[test]
    fn code_paths_resolve_from_document_then_repository_and_ignore_non_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::create_dir_all(dir.path().join("scratch/ada")).unwrap();
        std::fs::create_dir_all(dir.path().join("scratch/grace")).unwrap();
        let path = dir.path().join("scratch/ada/report.md");
        std::fs::write(&path, "report").unwrap();
        let sibling = dir.path().join("scratch/grace/report.md");
        std::fs::write(&sibling, "grace").unwrap();
        let local = dir.path().join("scratch/ada/hello world.md");
        std::fs::write(&local, "hello").unwrap();
        let doc = Document::load(path, Default::default()).unwrap();
        for reference in [
            "scratch/grace/report.md#review",
            "../grace/report.md#review",
        ] {
            let url = doc.code_link(reference).unwrap();
            assert_eq!(doc.destination(url.as_str()).unwrap(), sibling);
            assert_eq!(url.fragment(), Some("review"));
        }
        assert_eq!(
            doc.destination(doc.code_link("hello world.md").unwrap().as_str())
                .unwrap(),
            local
        );
        for reference in [
            "missing.md",
            "scratch/ada",
            "let x = 1",
            "https://example.com/report.md",
        ] {
            assert!(doc.code_link(reference).is_none(), "{reference}");
        }
    }

    #[test]
    fn resolves_relative_and_encoded_paths_without_changing_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.md");
        std::fs::write(&path, "[next](sub/hello%20world.md)").unwrap();
        let doc = Document::load(path, Default::default()).unwrap();
        assert_eq!(
            doc.destination("sub/hello%20world.md#heading").unwrap(),
            dir.path().join("sub/hello world.md")
        );
        let mut url = Url::from_file_path(dir.path().join("NEXT.MD")).unwrap();
        url.set_host(Some(&doc.environment.hostname)).unwrap();
        assert_eq!(
            doc.destination(url.as_str()).unwrap(),
            dir.path().join("NEXT.MD")
        );
        for target in [
            "https://example.com/test.md",
            "file://other-host/tmp/a.md",
            "index.md?x=1",
        ] {
            assert!(doc.destination(target).is_err(), "{target}");
        }
    }
}
