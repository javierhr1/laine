//! Which repository each consumer call belongs to when a folder has no `laine.toml`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

const FETCH_ORDERS: &str =
    "export const load = () => fetch(`${process.env.API_URL}/orders`, { method: 'GET' });\n";
const WRAPPED_ORDERS: &str =
    "export async function load() {\n  return apiClient.get('/orders');\n}\n";

const NOTICE: &str = "Consumers were inferred";

// A folder of repositories with a private LAINE_HOME.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "laine-attribution-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("projects")).unwrap();
        Self(root)
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.0.join("projects").join(relative)
    }

    fn repo(&self, name: &str, files: &[(&str, &str)]) -> &Self {
        let repo = self.path(name);
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        for (file, contents) in files {
            let file = repo.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, contents).unwrap();
        }
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "initial"]);
        self
    }

    // A repository that publishes `routes` through OpenAPI, plus its own sources.
    fn api(&self, name: &str, routes: &[&str], files: &[(&str, &str)]) -> &Self {
        let spec = spec(routes);
        let mut all = vec![("openapi.yaml", spec.as_str())];
        all.extend(files);
        self.repo(name, &all)
    }

    fn run(&self, args: &[&str], exit_code: i32) -> Value {
        let output = Command::new(env!("CARGO_BIN_EXE_laine"))
            .current_dir(self.0.join("projects"))
            .env("LAINE_HOME", self.0.join("state"))
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(exit_code), "{args:?} {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn consumers(&self, service: &str, path: &str, flags: &[&str]) -> Answer {
        let mut args = vec![
            "consumers",
            "--service",
            service,
            "--method",
            "GET",
            "--path",
            path,
            "--format",
            "json",
        ];
        args.extend(flags);
        Answer::new(self.run(&args, 0), |report| &report["consumers"])
    }

    // Publish only `routes` in the working tree and analyze the difference.
    fn after_change(&self, service: &str, routes: &[&str], exit_code: i32) -> Answer {
        let file = self.path(service).join("openapi.yaml");
        let committed = fs::read_to_string(&file).unwrap();
        fs::write(&file, spec(routes)).unwrap();
        let report = self.run(
            &[
                "analyze",
                "--repo",
                service,
                "--no-cache",
                "--format",
                "json",
            ],
            exit_code,
        );
        fs::write(&file, committed).unwrap();
        Answer::new(report, |report| &report["findings"][0]["consumers"])
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// The repositories a report names, and the ones with a diagnostic of their own. Every report also
// says once that its consumers were inferred, and never claims complete coverage.
#[derive(Debug)]
struct Answer {
    repos: Vec<String>,
    diagnosed: Vec<String>,
}

impl Answer {
    #[track_caller]
    fn new(mut report: Value, consumers: impl Fn(&Value) -> &Value) -> Self {
        assert_eq!(report["coverage"]["complete"], false, "{report:#}");
        let diagnostics = report["diagnostics"].as_array_mut().unwrap();
        let total = diagnostics.len();
        diagnostics.retain(|item| !item["remediation"].as_str().unwrap().contains(NOTICE));
        assert_eq!(total - diagnostics.len(), 1, "{report:#}");
        let names = |items: &Value| {
            let mut names: Vec<String> = items
                .as_array()
                .into_iter()
                .flatten()
                .map(|item| item["repo"].as_str().unwrap().to_owned())
                .collect();
            names.sort();
            names.dedup();
            names
        };
        Self {
            repos: names(consumers(&report)),
            diagnosed: names(&report["diagnostics"]),
        }
    }

    #[track_caller]
    fn confirms(&self, repos: &[&str]) {
        assert_eq!(self.repos, repos, "{self:?}");
        assert!(self.diagnosed.is_empty(), "{self:?}");
    }

    // The report names `repos` but says that `unsure` may be missing from them.
    #[track_caller]
    fn is_unsure_about(&self, unsure: &str, repos: &[&str]) {
        assert_eq!(self.repos, repos, "{self:?}");
        assert_eq!(self.diagnosed, [unsure], "{self:?}");
    }
}

fn spec(routes: &[&str]) -> String {
    let mut spec = "openapi: 3.0.3\ninfo: { title: API, version: '1' }\npaths:\n".to_owned();
    for route in routes {
        spec.push_str(&format!(
            "  {route}:\n    get:\n      responses:\n        '200': {{ description: OK }}\n"
        ));
    }
    spec
}

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(repo)
        .args(["-c", "user.name=Laine Test"])
        .args(["-c", "user.email=test@laine.local"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

#[test]
fn a_producer_that_calls_another_service_is_its_consumer() {
    let folder = Folder::new();
    folder.api("api", &["/orders", "/health"], &[]).api(
        "billing",
        &["/invoices"],
        &[("src/sync.ts", WRAPPED_ORDERS)],
    );

    folder
        .after_change("api", &["/health"], 2)
        .confirms(&["billing"]);
    folder.consumers("api", "/health", &[]).confirms(&[]);
    folder.consumers("billing", "/invoices", &[]).confirms(&[]);
}

const CREATE_ORDER: &str = "openapi: 3.0.3\ninfo: { title: API, version: '1' }\npaths:\n  /orders:\n    post:\n      responses:\n        '201': { description: Created }\n";

// A backend and a gateway that publish `POST /orders`, after the backend removes it.
fn without_backend_operation(gateway: &[(&str, &str)], exit_code: i32) -> Answer {
    let folder = Folder::new();
    let mut files = vec![("openapi.yaml", CREATE_ORDER)];
    folder.repo("backend", &files);
    files.extend(gateway);
    folder.repo("gateway", &files);
    folder.after_change("backend", &["/health"], exit_code)
}

#[test]
fn a_gateway_that_forwards_its_own_route_is_never_silently_ignored() {
    // Only its own shape says that this is a request, and nothing says who answers it.
    let forwards = [
        "export const createOrder = (payload) => client.post('/orders', payload);",
        "export const createOrder = payload => client.post('/orders', payload);",
        "export const createOrder = (payload: Order): Promise<Order> =>\n  client.post<Order>('/orders', payload);",
        "export const createOrder = (client, payload) => client.post('/orders', payload);",
        "export const createOrder = ({ body }) => client.post('/orders', JSON.stringify(body));",
        "export const createOrder = () => client.post('/orders', DEFAULT_ORDER);",
    ];
    // The registration of the gateway's own route is next to them.
    let route = "router.post('/orders', createOrder);\n";
    let files: Vec<_> = forwards
        .iter()
        .map(|call| format!("{call}\n{route}"))
        .collect();
    for source in &files {
        println!("{source}");
        without_backend_operation(&[("src/orders.ts", source)], 0).is_unsure_about("gateway", &[]);
    }

    // A base URL settles it.
    let source = format!(
        "import axios from 'axios';\nconst client = axios.create({{ baseURL: process.env.BACKEND_URL }});\n{}",
        files[0]
    );
    without_backend_operation(
        &[
            (".env.example", "BACKEND_URL=http://backend\n"),
            ("src/orders.ts", &source),
        ],
        2,
    )
    .confirms(&["gateway"]);
}

#[test]
fn a_route_registration_is_not_a_call() {
    let source = "router.post('/orders', createOrder);\n\
                  router.post('/orders', authenticate, (req, res) => res.json(create(req.body)));\n\
                  export const orders = (app) => app.post('/orders', createOrder);\n\
                  export const plugin = async (fastify, options) => fastify.post('/orders', createOrder);\n\
                  export const typed = (server: Server): Server => server.post('/orders', createOrder);\n\
                  export const inline = () => routes.post('/orders', async (req, res) => res.json(create(req.body)));\n";
    without_backend_operation(&[("src/routes.ts", source)], 0).confirms(&[]);
}

#[test]
fn a_producer_only_becomes_a_consumer_through_calls_that_are_requests() {
    let folder = Folder::new();
    folder.api("api", &["/orders"], &[]);
    for (name, call) in [
        (
            "options",
            "() => client.get('/orders', { params: { page: 1 } })",
        ),
        (
            "awaited",
            "async (body) => { await client.post('/orders', body); }",
        ),
        // A router that registers a handler could look the same.
        ("handler", "(body) => client.post('/orders', body)"),
    ] {
        let source = format!("export const call = {call};\n");
        folder.api(name, &["/own"], &[("src/client.ts", &source)]);
    }
    folder
        .consumers("api", "/orders", &[])
        .is_unsure_about("handler", &["options"]);
}

#[test]
fn two_services_can_consume_each_other() {
    let folder = Folder::new();
    folder
        .api(
            "orders",
            &["/orders"],
            &[(
                "src/invoices.ts",
                "export const invoices = () => apiClient.get('/invoices');\n",
            )],
        )
        .api(
            "billing",
            &["/invoices"],
            &[("src/sync.ts", WRAPPED_ORDERS)],
        );

    folder
        .consumers("orders", "/orders", &[])
        .confirms(&["billing"]);
    folder
        .consumers("billing", "/invoices", &[])
        .confirms(&["orders"]);
}

#[test]
fn calls_to_its_own_api_do_not_make_a_service_a_consumer_of_another() {
    let folder = Folder::new();
    folder
        .api("api", &["/orders", "/health"], &[])
        // An Express service registers `/health` and `/v1/orders`, and calls its own `/invoices`.
        .repo(
            "billing",
            &[
                ("package.json", r#"{"dependencies":{"express":"4"}}"#),
                (
                    "src/app.js",
                    "const express = require('express');\nconst app = express();\nconst v1 = express.Router();\n\
                     app.get('/health', (req, res) => res.json({}));\n\
                     app.get('/invoices', (req, res) => res.json([]));\n\
                     v1.get('/orders', (req, res) => res.json([]));\napp.use('/v1', v1);\n",
                ),
                (
                    "src/self.js",
                    "export const own = () => selfClient.get('/invoices');\n",
                ),
            ],
        );

    folder.consumers("api", "/health", &[]).confirms(&[]);
    folder.consumers("api", "/orders", &[]).confirms(&[]);
}

#[test]
fn a_call_to_a_route_the_service_also_publishes_is_never_confirmed() {
    let folder = Folder::new();
    folder.api("api", &["/orders"], &[]).api(
        "gateway",
        &["/orders"],
        &[("src/proxy.ts", WRAPPED_ORDERS)],
    );
    folder
        .consumers("api", "/orders", &[])
        .is_unsure_about("gateway", &[]);

    // A client that is known to reach the service itself says nothing about its other calls.
    let folder = Folder::new();
    folder.api("api", &["/orders"], &[]).api(
        "admin",
        &["/users"],
        &[(
            "src/client.ts",
            "export const users = () => apiClient.get('/users');\nexport const orders = () => apiClient.get('/orders');\n",
        )],
    );
    folder
        .consumers("api", "/orders", &[])
        .is_unsure_about("admin", &[]);
}

// Both backends publish `/orders`, so only `API_URL` tells the frontends apart.
#[test]
fn each_frontend_resolves_its_own_api_url() {
    let http = "import axios from 'axios';\nconst client = axios.create({ baseURL: process.env.API_URL });\nexport default client;\n";
    let imported = "import api from './http';\nexport async function load() {\n  return api.get('/orders');\n}\n";
    let folder = Folder::new();
    folder
        .api("east", &["/orders"], &[])
        .api("west", &["/orders"], &[]);
    for backend in ["east", "west"] {
        let env = format!("API_URL=http://{backend}\n");
        let env = (".env.example", env.as_str());
        folder
            .repo(
                &format!("fetch-{backend}"),
                &[env, ("src/client.ts", FETCH_ORDERS)],
            )
            .repo(
                &format!("axios-{backend}"),
                &[env, ("src/http.ts", http), ("src/client.ts", imported)],
            );
    }

    // The second round answers from the extraction cache.
    for _ in 0..2 {
        folder
            .consumers("east", "/orders", &[])
            .confirms(&["axios-east", "fetch-east"]);
        folder
            .consumers("west", "/orders", &[])
            .confirms(&["axios-west", "fetch-west"]);
    }
    folder
        .after_change("west", &["/health"], 2)
        .confirms(&["axios-west", "fetch-west"]);
}

#[test]
fn frontends_that_share_an_api_url_share_the_backend() {
    let folder = Folder::new();
    folder
        .api("east", &["/orders"], &[])
        .api("west", &["/orders"], &[]);
    for web in ["web-a", "web-b"] {
        folder.repo(
            web,
            &[
                (".env.example", "API_URL=http://west\n"),
                ("src/client.ts", FETCH_ORDERS),
            ],
        );
    }

    folder
        .consumers("west", "/orders", &[])
        .confirms(&["web-a", "web-b"]);
    folder.consumers("east", "/orders", &[]).confirms(&[]);
}

#[test]
fn a_variable_of_another_repository_is_never_used() {
    let folder = Folder::new();
    folder
        .api("api", &["/orders"], &[])
        .repo(
            "web-a",
            &[
                (".env.example", "API_URL=http://api\n"),
                ("src/a.ts", FETCH_ORDERS),
            ],
        )
        .repo("web-b", &[("src/b.ts", FETCH_ORDERS)]);

    folder
        .consumers("api", "/orders", &[])
        .is_unsure_about("web-b", &["web-a"]);
}

#[test]
fn a_route_with_two_publishers_needs_evidence_to_be_attributed() {
    let folder = Folder::new();
    folder
        .api("east", &["/orders", "/east"], &[])
        .api("west", &["/orders"], &[])
        .repo("web", &[("src/client.ts", WRAPPED_ORDERS)]);
    for service in ["east", "west"] {
        folder
            .consumers(service, "/orders", &[])
            .is_unsure_about("web", &[]);
        folder
            .after_change(service, &["/health"], 0)
            .is_unsure_about("web", &[]);
    }

    // A route that only one of them publishes tells which backend the same client reaches.
    folder.repo(
        "app",
        &[(
            "src/client.ts",
            "export const orders = () => apiClient.get('/orders');\nexport const east = () => apiClient.get('/east');\n",
        )],
    );
    folder
        .consumers("east", "/orders", &[])
        .is_unsure_about("web", &["app"]);
    folder
        .consumers("east", "/east", &[])
        .is_unsure_about("web", &["app"]);
    folder
        .consumers("west", "/orders", &[])
        .is_unsure_about("web", &[]);
}

#[test]
fn an_unresolved_api_url_makes_coverage_incomplete() {
    let sources = [
        ("direct", "src/client.ts", FETCH_ORDERS),
        (
            "constant",
            "src/client.ts",
            "const API = process.env.API_URL;\nexport const load = () => fetch(`${API}/orders`, { method: 'GET' });\n",
        ),
        (
            "host",
            "src/client.ts",
            "export const load = () => fetch(`http://${process.env.API_URL}/orders`, { method: 'GET' });\n",
        ),
        (
            "helper",
            "src/client.ts",
            "const get = (path) => fetch(`${process.env.API_URL}${path}`, { method: 'GET' });\nexport const load = () => get('/orders');\n",
        ),
        (
            "python",
            "client.py",
            "import os\nimport requests\n\ndef load():\n    return requests.get(f\"{os.environ['API_URL']}/orders\")\n",
        ),
        (
            "php",
            "app/Client.php",
            "<?php\nuse Illuminate\\Support\\Facades\\Http;\nfunction load() {\n    return Http::get(env('API_URL') . '/orders');\n}\n",
        ),
    ];
    for env in [
        "",
        "API_URL=http://localhost:3000\n",
        "API_URL=https://api.shop.example/v1\n",
    ] {
        let folder = Folder::new();
        folder.api("api", &["/orders", "/health"], &[]);
        let mut names = Vec::new();
        for (name, file, source) in sources {
            // A scheme before a complete URL is not a URL.
            if name == "host" && !env.is_empty() {
                continue;
            }
            folder.repo(name, &[(file, source), (".env.example", env)]);
            names.push(name);
        }
        names.sort();
        for answer in [
            folder.consumers("api", "/orders", &[]),
            folder.after_change("api", &["/health"], 0),
        ] {
            assert!(
                answer.repos.is_empty() && !answer.diagnosed.is_empty(),
                "{answer:?}"
            );
            assert_eq!(answer.diagnosed, names, "{env:?}");
        }
    }

    // An external call that no repository could serve adds no diagnostic of its own.
    let folder = Folder::new();
    folder.api("api", &["/orders"], &[]).repo(
        "web",
        &[(
            "src/client.ts",
            "export const pay = () => fetch(`${process.env.PAYMENTS_URL}/charges`, { method: 'GET' });\n",
        )],
    );
    folder.consumers("api", "/orders", &[]).confirms(&[]);
}

#[test]
fn a_client_with_a_visible_base_url_is_not_confirmed_against_it() {
    for (env, found) in [
        // The routes still point at `api`, but nothing resolves the base.
        ("", &["web"][..]),
        ("API_URL=http://localhost:3000\n", &["web"][..]),
        // The base names a host outside the workspace.
        ("API_URL=https://api.shop.example\n", &[][..]),
    ] {
        let folder = Folder::new();
        folder.api("api", &["/orders"], &[]).repo(
            "web",
            &[
                (".env.example", env),
                (
                    "src/client.ts",
                    "import axios from 'axios';\nconst api = axios.create({ baseURL: process.env.API_URL });\nexport async function load() {\n  return api.get('/orders');\n}\n",
                ),
            ],
        );
        folder
            .consumers("api", "/orders", &[])
            .is_unsure_about("web", found);
    }
}

#[test]
fn api_url_is_read_at_the_requested_revision() {
    let folder = Folder::new();
    folder
        .api("east", &["/orders"], &[])
        .api("west", &["/orders"], &[])
        .repo(
            "web",
            &[
                (".env.example", "API_URL=http://east\n"),
                ("src/client.ts", FETCH_ORDERS),
            ],
        );
    fs::write(folder.path("web/.env.example"), "API_URL=http://west\n").unwrap();

    let worktree = ["--consumer-revision", "worktree"];
    for _ in 0..2 {
        folder.consumers("east", "/orders", &[]).confirms(&["web"]);
        folder.consumers("west", "/orders", &[]).confirms(&[]);
        folder.consumers("east", "/orders", &worktree).confirms(&[]);
        folder
            .consumers("west", "/orders", &worktree)
            .confirms(&["web"]);
    }
}

#[test]
fn one_repository_can_call_two_backends() {
    let by_variable = "export const orders = () => fetch(`${process.env.ORDERS_URL}/items`, { method: 'GET' });\n\
                       export const billing = () => fetch(`${process.env.BILLING_URL}/items`, { method: 'GET' });\n";
    let folder = Folder::new();
    folder
        .api("orders", &["/items"], &[])
        .api("billing", &["/items"], &[])
        .repo(
            "web",
            &[
                (
                    ".env.example",
                    "ORDERS_URL=http://orders\nBILLING_URL=http://billing\n",
                ),
                ("src/client.ts", by_variable),
            ],
        );
    folder.consumers("orders", "/items", &[]).confirms(&["web"]);
    folder
        .consumers("billing", "/items", &[])
        .confirms(&["web"]);

    // A resolved URL does not answer for the wrapper next to it.
    let one_line = "export const all = () => Promise.all([apiClient.get('/orders'), fetch('http://billing/invoices', { method: 'GET' })]);\n";
    let folder = Folder::new();
    folder
        .api("orders", &["/orders"], &[])
        .api("billing", &["/invoices"], &[])
        .repo("web", &[("src/client.ts", one_line)]);
    for (service, path) in [("orders", "/orders"), ("billing", "/invoices")] {
        folder.consumers(service, path, &[]).confirms(&["web"]);
    }

    // One client behind a gateway: every call goes to the only publisher of its route, including
    // the one whose path is a constant. `/status` has two publishers.
    let gateway = "const STATEMENTS = '/statements';\n\
                   export const a = () => apiClient.get('/orders');\n\
                   export const b = () => apiClient.get('/orders/1');\n\
                   export const c = () => apiClient.get('/invoices');\n\
                   export const d = () => apiClient.get(STATEMENTS);\n";
    let folder = Folder::new();
    folder
        .api("orders", &["/orders", "/orders/{id}", "/status"], &[])
        .api("billing", &["/invoices", "/statements", "/status"], &[])
        .repo("web", &[("src/client.ts", gateway)]);
    for (service, path) in [
        ("orders", "/orders"),
        ("billing", "/invoices"),
        ("billing", "/statements"),
    ] {
        folder.consumers(service, path, &[]).confirms(&["web"]);
    }
    // The literal path is unknown to every producer, but the constant one is not.
    let constant = "const INVOICES = '/invoices';\n\
                    export const a = () => apiClient.get('/other');\n\
                    export const b = () => apiClient.get(INVOICES);\n";
    folder
        .repo("constant", &[("src/client.ts", constant)])
        .consumers("billing", "/invoices", &[])
        .confirms(&["constant", "web"]);
    fs::write(
        folder.path("constant").join("src/client.ts"),
        constant.replace("export const a = () => apiClient.get('/other');\n", ""),
    )
    .unwrap();
    folder
        .consumers("billing", "/invoices", &["--consumer-revision", "worktree"])
        .confirms(&["constant", "web"]);
    folder.consumers("orders", "/status", &[]).confirms(&[]);
    folder
        .after_change("billing", &["/statements", "/status"], 2)
        .confirms(&["constant", "web"]);

    folder.repo(
        "app",
        &[(
            "src/client.ts",
            &format!("{gateway}export const e = () => apiClient.get('/status');\n"),
        )],
    );
    folder
        .consumers("orders", "/orders", &[])
        .is_unsure_about("app", &["app", "web"]);
    folder
        .consumers("orders", "/status", &[])
        .is_unsure_about("app", &[]);
}
