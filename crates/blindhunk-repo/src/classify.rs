use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    Policy,
    Requirements,
    Ci,
    Environment,
    TestFixtures,
    Tests,
    Docs,
    Source,
    Unknown,
}

impl Class {
    pub const ALL: [Class; 9] = [
        Class::Policy,
        Class::Requirements,
        Class::Ci,
        Class::Environment,
        Class::TestFixtures,
        Class::Tests,
        Class::Docs,
        Class::Source,
        Class::Unknown,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Policy => "policy",
            Self::Requirements => "requirements",
            Self::Ci => "ci",
            Self::Environment => "environment",
            Self::TestFixtures => "test_fixtures",
            Self::Tests => "tests",
            Self::Docs => "docs",
            Self::Source => "source",
            Self::Unknown => "unknown",
        }
    }
}

/// Glob over workspace-relative `/` paths. A leading `/` roots it at the workspace root; any other
/// pattern matches at any depth (spec REQ-006: "any depth unless rooted"): without `/` against the
/// basename, with `/` as if prefixed by `**/`. `*` and `?` stay inside one segment; a `**` segment
/// spans zero or more segments (at least one when last).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pattern {
    basename_only: bool,
    segments: Vec<String>,
}

impl Pattern {
    pub fn new(glob: &str) -> Self {
        let basename_only = !glob.contains('/');
        let mut segments: Vec<String> = glob
            .trim_start_matches('/')
            .split('/')
            .map(str::to_string)
            .collect();
        if !basename_only && !glob.starts_with('/') && segments[0] != "**" {
            segments.insert(0, "**".to_string());
        }
        Self {
            basename_only,
            segments,
        }
    }

    pub fn matches(&self, path: &str) -> bool {
        let parts: Vec<&str> = path.split('/').collect();
        self.matches_parts(&parts)
    }

    /// `parts` is the path already split on `/` (non-empty).
    pub fn matches_parts(&self, parts: &[&str]) -> bool {
        if self.basename_only {
            return segment_matches(&self.segments[0], parts[parts.len() - 1]);
        }
        segments_match(&self.segments, parts)
    }
}

fn segments_match(pattern: &[String], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((first, [])) if first == "**" => !path.is_empty(),
        Some((first, rest)) if first == "**" => {
            (0..=path.len()).any(|skip| segments_match(rest, &path[skip..]))
        }
        Some((first, rest)) => path
            .split_first()
            .is_some_and(|(head, tail)| segment_matches(first, head) && segments_match(rest, tail)),
    }
}

fn segment_matches(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        match p.get(pi) {
            Some(b'*') => {
                star = Some((pi, ti));
                pi += 1;
            }
            Some(&c) if c == b'?' || c == t[ti] => {
                pi += 1;
                ti += 1;
            }
            _ => match star {
                Some((sp, st)) => {
                    pi = sp + 1;
                    ti = st + 1;
                    star = Some((sp, st + 1));
                }
                None => return false,
            },
        }
    }
    p[pi..].iter().all(|&c| c == b'*')
}

struct Row {
    class: Class,
    patterns: &'static [&'static str],
    except: &'static [&'static str],
}

const SOURCE_EXTENSIONS: [&str; 26] = [
    "rs", "py", "pyi", "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "go", "rb", "java",
    "kt", "c", "h", "cc", "cpp", "hpp", "cs", "swift", "php", "sh", "bhx", "bhxt",
];

// Spec REQ-006 classification v1; row order is match order (first match wins).
const TABLE: [Row; 7] = [
    Row {
        class: Class::Policy,
        patterns: &["/.blindhunk.toml", "/.blindhunk/**"],
        except: &["/.blindhunk/requirements/**"],
    },
    Row {
        class: Class::Requirements,
        patterns: &["/.blindhunk/requirements/**"],
        except: &[],
    },
    Row {
        class: Class::Ci,
        patterns: &[
            "/.github/workflows/**",
            "/.gitlab-ci.yml",
            "/.circleci/**",
            "/azure-pipelines.yml",
            "/Jenkinsfile",
            "/.buildkite/**",
        ],
        except: &[],
    },
    Row {
        class: Class::Environment,
        patterns: &[
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain*",
            "package.json",
            "package-lock.json",
            "npm-shrinkwrap.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "tsconfig*.json",
            ".nvmrc",
            ".node-version",
            "pyproject.toml",
            "uv.lock",
            "poetry.lock",
            "requirements*.txt",
            "setup.cfg",
            "setup.py",
            ".python-version",
            "go.mod",
            "go.sum",
            "Gemfile",
            "Gemfile.lock",
            "*.gemspec",
            ".ruby-version",
            ".tool-versions",
            "Makefile",
            "justfile",
            "Dockerfile*",
        ],
        except: &[],
    },
    Row {
        class: Class::TestFixtures,
        patterns: &[
            "**/fixtures/**",
            "**/testdata/**",
            "**/__snapshots__/**",
            "**/conftest.py",
        ],
        except: &[],
    },
    Row {
        class: Class::Tests,
        patterns: &[
            "**/tests/**",
            "**/test/**",
            "**/__tests__/**",
            "**/spec/**",
            "*_test.*",
            "test_*.py",
            "*.test.*",
            "*.spec.*",
            "*_spec.rb",
            "*Test.java",
        ],
        except: &[],
    },
    Row {
        class: Class::Docs,
        patterns: &["*.md", "*.rst", "*.txt", "/docs/**", "LICENSE*"],
        except: &[],
    },
];

type CompiledRow = (Class, Vec<Pattern>, Vec<Pattern>);

fn compiled() -> &'static [CompiledRow] {
    static COMPILED: OnceLock<Vec<CompiledRow>> = OnceLock::new();
    COMPILED.get_or_init(|| {
        let build = |globs: &[&str]| globs.iter().map(|g| Pattern::new(g)).collect();
        TABLE
            .iter()
            .map(|r| (r.class, build(r.patterns), build(r.except)))
            .collect()
    })
}

/// Classifies a workspace-relative path with table v1.
pub fn classify(path: &str) -> Class {
    let parts: Vec<&str> = path.split('/').collect();
    for (class, patterns, except) in compiled() {
        if patterns.iter().any(|p| p.matches_parts(&parts))
            && !except.iter().any(|p| p.matches_parts(&parts))
        {
            return *class;
        }
    }
    let basename = path.rsplit('/').next().unwrap_or(path);
    match basename.rsplit_once('.') {
        Some((_, ext)) if SOURCE_EXTENSIONS.contains(&ext) => Class::Source,
        _ => Class::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_table_first_match_wins() {
        let table: &[(&str, Class)] = &[
            ("tests/fixtures/data.json", Class::TestFixtures),
            ("Cargo.lock", Class::Environment),
            ("tsconfig.json", Class::Environment),
            (".blindhunk.toml", Class::Policy),
            ("tests/a_test.rs", Class::Tests),
            ("src/main.rs", Class::Source),
            (".blindhunk/requirements/x", Class::Requirements),
            (".blindhunk/other/x.toml", Class::Policy),
            (".blindhunk/policy.toml", Class::Policy),
            ("notes/requirements-dev.txt", Class::Environment),
            ("docs/a.txt", Class::Docs),
            ("x.toml", Class::Unknown),
            (".github/workflows/ci.yml", Class::Ci),
            (".gitlab-ci.yml", Class::Ci),
            (".circleci/config.yml", Class::Ci),
            ("azure-pipelines.yml", Class::Ci),
            ("Jenkinsfile", Class::Ci),
            (".buildkite/pipeline.yml", Class::Ci),
            ("crates/a/Cargo.toml", Class::Environment),
            ("rust-toolchain.toml", Class::Environment),
            ("Dockerfile.dev", Class::Environment),
            ("a/b/tsconfig.build.json", Class::Environment),
            ("x.gemspec", Class::Environment),
            ("Makefile", Class::Environment),
            ("pkg/testdata/a.bin", Class::TestFixtures),
            ("a/__snapshots__/s.snap", Class::TestFixtures),
            ("conftest.py", Class::TestFixtures),
            ("pkg/conftest.py", Class::TestFixtures),
            ("tests/fixtures/x.rs", Class::TestFixtures),
            ("src/__tests__/a.ts", Class::Tests),
            ("spec/a_spec.rb", Class::Tests),
            ("src/foo_test.go", Class::Tests),
            ("test_a.py", Class::Tests),
            ("src/a.test.ts", Class::Tests),
            ("src/a.spec.ts", Class::Tests),
            ("src/ATest.java", Class::Tests),
            ("README.md", Class::Docs),
            ("a/b.rst", Class::Docs),
            ("docs/img.png", Class::Docs),
            ("LICENSE-MIT", Class::Docs),
            ("a.py", Class::Source),
            ("a.bhxt", Class::Source),
            ("a.sh", Class::Source),
            ("docs/a.rs", Class::Docs),
            ("src/.blindhunk.toml", Class::Unknown),
            ("blindhunk/a.xyz", Class::Unknown),
            ("src/tests", Class::Unknown),
            ("fixtures/Cargo.toml", Class::Environment),
            ("tests/requirements.txt", Class::Environment),
            ("tests/notes.md", Class::Tests),
        ];
        for (path, class) in table {
            assert_eq!(classify(path), *class, "{path}");
        }
        assert_eq!(Class::ALL.len(), 9);
    }

    #[test]
    fn non_rooted_patterns_match_at_any_depth() {
        let m = |glob: &str, path: &str| Pattern::new(glob).matches(path);
        assert!(m("src/*.rs", "src/x.rs"));
        assert!(m("src/*.rs", "a/src/x.rs"));
        assert!(m("src/*.rs", "a/b/src/x.rs"));
        assert!(!m("src/*.rs", "a/src/b/x.rs"));
        assert!(!m("/src/*.rs", "a/src/x.rs"));
        assert!(m("/src/*.rs", "src/x.rs"));
    }

    // Literal lists copied from spec REQ-006 (not derived from TABLE), one example per entry.
    fn example(glob: &str) -> String {
        glob.trim_start_matches('/')
            .replace("**", "x")
            .replace('*', "a")
    }

    #[test]
    fn every_spec_v1_pattern_classifies() {
        let rows: &[(Class, &[&str])] = &[
            (Class::Policy, &["/.blindhunk.toml", "/.blindhunk/**"]),
            (Class::Requirements, &["/.blindhunk/requirements/**"]),
            (
                Class::Ci,
                &[
                    "/.github/workflows/**",
                    "/.gitlab-ci.yml",
                    "/.circleci/**",
                    "/azure-pipelines.yml",
                    "/Jenkinsfile",
                    "/.buildkite/**",
                ],
            ),
            (
                Class::Environment,
                &[
                    "Cargo.toml",
                    "Cargo.lock",
                    "rust-toolchain*",
                    "package.json",
                    "package-lock.json",
                    "npm-shrinkwrap.json",
                    "pnpm-lock.yaml",
                    "yarn.lock",
                    "tsconfig*.json",
                    ".nvmrc",
                    ".node-version",
                    "pyproject.toml",
                    "uv.lock",
                    "poetry.lock",
                    "requirements*.txt",
                    "setup.cfg",
                    "setup.py",
                    ".python-version",
                    "go.mod",
                    "go.sum",
                    "Gemfile",
                    "Gemfile.lock",
                    "*.gemspec",
                    ".ruby-version",
                    ".tool-versions",
                    "Makefile",
                    "justfile",
                    "Dockerfile*",
                ],
            ),
            (
                Class::TestFixtures,
                &[
                    "**/fixtures/**",
                    "**/testdata/**",
                    "**/__snapshots__/**",
                    "**/conftest.py",
                ],
            ),
            (
                Class::Tests,
                &[
                    "**/tests/**",
                    "**/test/**",
                    "**/__tests__/**",
                    "**/spec/**",
                    "*_test.*",
                    "test_*.py",
                    "*.test.*",
                    "*.spec.*",
                    "*_spec.rb",
                    "*Test.java",
                ],
            ),
            (
                Class::Docs,
                &["*.md", "*.rst", "*.txt", "/docs/**", "LICENSE*"],
            ),
        ];
        for (class, globs) in rows {
            for glob in *globs {
                let path = example(glob);
                assert_eq!(classify(&path), *class, "{glob} -> {path}");
                if !glob.starts_with('/') {
                    let nested = format!("pkg/sub/{path}");
                    assert_eq!(classify(&nested), *class, "{glob} -> {nested}");
                }
            }
        }
        let extensions = [
            "rs", "py", "pyi", "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "go", "rb",
            "java", "kt", "c", "h", "cc", "cpp", "hpp", "cs", "swift", "php", "sh", "bhx", "bhxt",
        ];
        for ext in extensions {
            assert_eq!(classify(&format!("lib/mod.{ext}")), Class::Source, "{ext}");
        }
    }

    #[test]
    fn glob_rooted_basename_and_double_star() {
        let m = |glob: &str, path: &str| Pattern::new(glob).matches(path);
        assert!(m("/a.toml", "a.toml"));
        assert!(!m("/a.toml", "x/a.toml"));
        assert!(m("a.toml", "x/y/a.toml"));
        assert!(m("a.toml", "a.toml"));
        assert!(!m("a.toml", "a.toml/b"));
        assert!(m("*.rs", "x/y/z.rs"));
        assert!(!m("*.rs", "x/z.rsx"));
        assert!(m("/d/**", "d/a"));
        assert!(m("/d/**", "d/a/b"));
        assert!(!m("/d/**", "d"));
        assert!(!m("/d/**", "e/d/a"));
        assert!(m("**/f/**", "f/a"));
        assert!(m("**/f/**", "x/y/f/a/b"));
        assert!(!m("**/f/**", "x/ff/a"));
        assert!(m("a/**/b", "a/b"));
        assert!(m("a/**/b", "a/x/y/b"));
        assert!(m("a/*/b", "a/x/b"));
        assert!(!m("a/*/b", "a/x/y/b"));
        assert!(m("t?st.rs", "test.rs"));
        assert!(!m("t?st.rs", "t/st.rs"));
        assert!(m("rust-toolchain*", "rust-toolchain"));
        assert!(m("*_test.*", "a_test.rs"));
        assert!(!m("*_test.*", "a_test"));
        assert!(m("*a*b*", "xxaxxbxx"));
        assert!(!m("*a*b*", "xxbxxaxx"));
    }
}
