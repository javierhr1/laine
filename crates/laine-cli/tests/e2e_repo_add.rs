use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use laine_core::config::{RouteFramework, ServiceConfig, WorkspaceConfig};

const SPEC: &str = "openapi: 3.0.3\ninfo: { title: API, version: '1' }\npaths: {}\n";
const CONSUMER_ONLY: &str = "No OpenAPI file or backend framework detected, so 'NAME' was added as a consumer only. To make it an API, remove it and add it again with --openapi or --framework.";

// A scratch directory holding Git checkouts, removed when the test ends.
struct Projects(PathBuf);

impl Projects {
    fn new(label: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("laine-e2e-repo-add-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn repo(&self, name: &str, files: &[(&str, &str)]) {
        let dir = self.0.join(name);
        fs::create_dir_all(&dir).unwrap();
        let status = Command::new("git")
            .current_dir(&dir)
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(status.success());
        for (file, content) in files {
            self.write(&format!("{name}/{file}"), content);
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_laine"))
            .current_dir(&self.0)
            .env("LAINE_HOME", self.0.join(".home"))
            .args(args)
            .output()
            .unwrap()
    }

    fn succeed(&self, args: &[&str]) -> Vec<String> {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        [output.stdout, output.stderr]
            .iter()
            .flat_map(|stream| {
                String::from_utf8_lossy(stream)
                    .lines()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn config(&self, file: &str) -> WorkspaceConfig {
        WorkspaceConfig::load_from_path(&self.0.join(file)).unwrap()
    }

    fn service(&self, file: &str, name: &str) -> ServiceConfig {
        self.config(file).find_service(name).unwrap().clone()
    }
}

impl Drop for Projects {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Case {
    name: &'static str,
    files: &'static [(&'static str, &'static str)],
    openapi: Option<&'static str>,
    routes: Option<(
        RouteFramework,
        &'static [&'static str],
        Option<&'static str>,
    )>,
    detected: Option<&'static str>,
}

const CASES: &[Case] = &[
    Case {
        name: "laravel-api",
        files: &[("artisan", ""), ("routes/api.php", "<?php\n")],
        openapi: None,
        routes: Some((RouteFramework::Laravel, &["routes/api.php"], Some("/api"))),
        detected: Some("framework laravel (files routes/api.php, prefix /api)"),
    },
    Case {
        name: "laravel-web",
        files: &[("artisan", ""), ("routes/web.php", "<?php\n")],
        openapi: None,
        routes: Some((RouteFramework::Laravel, &["routes/web.php"], None)),
        detected: Some("framework laravel (files routes/web.php)"),
    },
    Case {
        name: "express-api",
        files: &[("package.json", r#"{"dependencies":{"express":"5"}}"#)],
        openapi: None,
        routes: Some((RouteFramework::Express, &[], None)),
        detected: Some("framework express"),
    },
    Case {
        name: "fastify-api",
        files: &[("package.json", r#"{"dependencies":{"fastify":"5"}}"#)],
        openapi: None,
        routes: Some((RouteFramework::Fastify, &[], None)),
        detected: Some("framework fastify"),
    },
    Case {
        name: "fastapi-api",
        files: &[("requirements.txt", "fastapi\n")],
        openapi: None,
        routes: Some((RouteFramework::FastApi, &[], None)),
        detected: Some("framework fastapi"),
    },
    Case {
        name: "flask-api",
        files: &[("pyproject.toml", "[project]\ndependencies = ['flask']\n")],
        openapi: None,
        routes: Some((RouteFramework::Flask, &[], None)),
        detected: Some("framework flask"),
    },
    Case {
        name: "spec-api",
        files: &[("openapi.yaml", SPEC), ("openapi.json", "{}")],
        openapi: Some("openapi.yaml"),
        routes: None,
        detected: Some("OpenAPI openapi.yaml"),
    },
    Case {
        name: "spec-express-api",
        files: &[
            ("docs/openapi.yaml", SPEC),
            (
                "package.json",
                r#"{"dependencies":{"express":"5","fastify":"5"}}"#,
            ),
        ],
        openapi: Some("docs/openapi.yaml"),
        routes: Some((RouteFramework::Express, &[], None)),
        detected: Some("OpenAPI docs/openapi.yaml, framework express"),
    },
    Case {
        name: "web-app",
        files: &[("package.json", r#"{"dependencies":{"vue":"3"}}"#)],
        openapi: None,
        routes: None,
        detected: None,
    },
];

fn detected_line(name: &str, detected: Option<&str>) -> String {
    match detected {
        Some(found) => format!("Detected {found}; set base URL http://{name}."),
        None => CONSUMER_ONLY.replace("NAME", name),
    }
}

#[test]
fn detects_each_repository_kind_and_writes_what_init_scan_writes() {
    let projects = Projects::new("detect");
    for case in CASES {
        projects.repo(case.name, case.files);
    }
    projects.succeed(&["init", "--path", "scanned.toml", "--scan", ".", "--all"]);

    for case in CASES {
        let lines = projects.succeed(&["repo", "add", case.name, "--config", "added.toml"]);
        let message = detected_line(case.name, case.detected);
        assert!(lines.contains(&message), "{}: {lines:?}", case.name);

        let added = projects.service("added.toml", case.name);
        assert_eq!(
            added.openapi,
            case.openapi.map(PathBuf::from),
            "{}",
            case.name
        );
        let routes = added.routes.as_ref().map(|routes| {
            (
                routes.framework,
                routes.files.clone(),
                routes.prefix.clone(),
            )
        });
        let expected = case.routes.map(|(framework, files, prefix)| {
            (
                framework,
                files.iter().map(PathBuf::from).collect::<Vec<_>>(),
                prefix.map(str::to_owned),
            )
        });
        assert_eq!(routes, expected, "{}", case.name);

        // The two commands differ only in how they store the checkout path.
        let mut scanned = projects.service("scanned.toml", case.name);
        assert_eq!(
            fs::canonicalize(&scanned.path).unwrap(),
            fs::canonicalize(projects.0.join(&added.path)).unwrap()
        );
        scanned.path.clone_from(&added.path);
        assert_eq!(added, scanned);
    }
}

#[test]
fn detects_inside_an_explicit_or_inferred_subdirectory() {
    let projects = Projects::new("monorepo");
    projects.repo(
        "monorepo",
        &[
            ("package.json", r#"{"dependencies":{"express":"5"}}"#),
            ("apps/billing/openapi.yaml", SPEC),
            ("apps/catalog/requirements.txt", "fastapi\n"),
        ],
    );

    let lines = projects.succeed(&[
        "repo",
        "add",
        "monorepo",
        "--subdir",
        "apps/billing",
        "--name",
        "billing",
    ]);
    let message = detected_line("billing", Some("OpenAPI openapi.yaml"));
    assert!(lines.contains(&message), "{lines:?}");
    projects.succeed(&["repo", "add", "monorepo/apps/catalog", "--name", "catalog"]);

    let billing = projects.service("laine.toml", "billing");
    assert_eq!(billing.subdir, Some(PathBuf::from("apps/billing")));
    assert_eq!(billing.openapi, Some(PathBuf::from("openapi.yaml")));
    assert_eq!(billing.routes, None);
    let catalog = projects.service("laine.toml", "catalog");
    assert_eq!(catalog.subdir, Some(PathBuf::from("apps/catalog")));
    assert_eq!(catalog.openapi, None);
    assert_eq!(catalog.routes.unwrap().framework, RouteFramework::FastApi);
}

#[test]
fn explicit_flags_turn_detection_off() {
    let projects = Projects::new("explicit");
    let files = [
        ("openapi.yaml", SPEC),
        ("artisan", ""),
        ("routes/api.php", "<?php\n"),
    ];
    projects.repo("first", &files);
    projects.repo("second", &files);

    let mut lines = projects.succeed(&["repo", "add", "first", "--framework", "flask"]);
    lines.extend(projects.succeed(&["repo", "add", "second", "--openapi", "spec.yaml"]));
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with("Detected") || line.contains("consumer only")),
        "{lines:?}"
    );

    let first = projects.service("laine.toml", "first");
    assert_eq!(first.openapi, None);
    let routes = first.routes.unwrap();
    assert_eq!(routes.framework, RouteFramework::Flask);
    assert!(routes.files.is_empty());
    assert_eq!(routes.prefix, None);
    assert!(first.base_urls.is_empty());

    let second = projects.service("laine.toml", "second");
    assert_eq!(second.openapi, Some(PathBuf::from("spec.yaml")));
    assert_eq!(second.routes, None);
    assert!(second.base_urls.is_empty());
}

#[test]
fn explicit_base_urls_replace_the_default_and_other_services_are_untouched() {
    let projects = Projects::new("preserve");
    projects.repo("orders-api", &[("openapi.yaml", SPEC)]);
    projects.write(
        "laine.toml",
        "version = 1\n\n[env]\nAPI_URL = \"https://kept.example.test\"\n\n[[services]]\nname = \"legacy\"\npath = \"legacy\"\nbase_urls = [\"https://legacy.example.test\"]\n",
    );
    projects.write(
        "orders-api/.env.example",
        "API_URL=https://other.example.test\n",
    );
    let before = projects.config("laine.toml");

    let lines = projects.succeed(&[
        "repo",
        "add",
        "orders-api",
        "--base-url",
        "https://orders.example.test",
    ]);
    assert!(
        lines.contains(&"Detected OpenAPI openapi.yaml.".to_owned()),
        "{lines:?}"
    );

    let after = projects.config("laine.toml");
    assert_eq!(after.services[0], before.services[0]);
    assert_eq!(after.env, before.env);
    assert_eq!(after.services[1].base_urls, ["https://orders.example.test"]);
}

#[test]
fn warns_about_a_manifest_that_detection_cannot_use() {
    let projects = Projects::new("unusable");
    projects.repo("broken", &[("package.json", "{")]);

    let lines = projects.succeed(&["repo", "add", "broken"]);
    assert!(
        lines.contains(
            &"Warning: detection could not use package.json: File could not be parsed.".to_owned()
        ),
        "{lines:?}"
    );
    assert!(lines.contains(&detected_line("broken", None)), "{lines:?}");
}

#[test]
fn accepts_both_spellings_of_fastapi() {
    let projects = Projects::new("spelling");
    for (name, spelling) in [("main-name", "fastapi"), ("alias", "fast-api")] {
        projects.repo(name, &[]);
        projects.succeed(&["repo", "add", name, "--framework", spelling]);
        let routes = projects.service("laine.toml", name).routes.unwrap();
        assert_eq!(routes.framework, RouteFramework::FastApi);
    }

    let help = projects.succeed(&["repo", "add", "--help"]).join("\n");
    assert!(help.contains("fastapi"), "{help}");
    assert!(Path::new(&projects.0).join("laine.toml").is_file());
    let raw = fs::read_to_string(projects.0.join("laine.toml")).unwrap();
    assert!(raw.contains("framework = \"fastapi\""), "{raw}");
}
