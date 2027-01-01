//! `builtins.cache` and `builtins.address`
//! (docs/explanation/cached-calls.md): what finds a call again, what a call
//! may read, and that its result is the one an ordinary evaluation gives.
#![cfg(unix)]

use iets_e2e::{hermetic, store};

use hermetic::{Iets, stderr, stdout};
use rstest::{fixture, rstest};

use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};
use std::{fs, thread};
use tempfile::TempDir;

struct Project {
    dir: TempDir,
    bin: Iets,
}

#[fixture]
fn project() -> Project {
    let p = Project {
        dir: tempfile::tempdir().unwrap(),
        bin: hermetic::bin(),
    };
    p.write("iets.toml", "");
    p
}

struct Run {
    ok: bool,
    out: String,
    err: String,
}

impl Run {
    /// `(found, run)` of the `calls:` line of `--timings`.
    fn calls(&self) -> (u32, u32) {
        let Some(line) = self.err.lines().find_map(|l| l.strip_prefix("calls: ")) else {
            return (0, 0);
        };
        let n: Vec<u32> = line.split(' ').filter_map(|w| w.parse().ok()).collect();
        (n[0], n[1])
    }
}

impl Project {
    fn write(&self, name: &str, text: &str) {
        let p = self.dir.path().join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    fn eval(&self, args: &[&str]) -> Run {
        self.eval_in(".", args)
    }

    fn eval_in(&self, folder: &str, args: &[&str]) -> Run {
        let o = (self.bin.cmd())
            .env("IETS_CACHE_DIR", self.dir.path().join("cache"))
            .env("IETS_CALL_TEST", "from the environment")
            .current_dir(self.dir.path().join(folder))
            .args(["eval", "--no-tracing-cache", "--timings", "--json"])
            .args(args)
            .output()
            .unwrap();
        Run {
            ok: o.status.success(),
            out: stdout(&o).trim_end().to_owned(),
            err: stderr(&o),
        }
    }

    /// The output of a run that must succeed, and its `(found, run)`.
    fn get(&self, args: &[&str]) -> (String, (u32, u32)) {
        let r = self.eval(args);
        assert!(r.ok, "{}", r.err);
        let calls = r.calls();
        (r.out, calls)
    }

    fn fails(&self, args: &[&str]) -> String {
        let r = self.eval(args);
        assert!(!r.ok, "{}", r.out);
        r.err
    }
}

#[rstest]
fn a_call_runs_again_only_for_what_it_takes(project: Project) {
    let call = "builtins.cache { src = ./src; n = 2; } ({ src, n }:
      map (name: { inherit name n; }) (builtins.attrNames (builtins.readDir src)))";
    project.write("src/a", "one");
    project.write("other", "one");
    project.write("default.nix", call);
    let args = ["default.nix"];
    let first = r#"[{"n":2,"name":"a"}]"#;
    assert_eq!(project.get(&args), (first.into(), (0, 1)));
    assert_eq!(project.get(&args), (first.into(), (1, 0)));

    project.write("other", "two");
    project.write("default.nix", &format!("# moved\n\nlet x = 1; in\n{call}"));
    assert_eq!(project.get(&args).1, (1, 0), "an edit elsewhere");
    project.write("default.nix", &call.replace("map", "# why\n  map"));
    assert_eq!(project.get(&args).1, (1, 0), "a comment in the function");

    project.write("src/a", "two");
    assert_eq!(
        project.get(&args),
        (first.into(), (0, 1)),
        "a file it takes"
    );
    project.write("default.nix", &call.replace("n = 2", "n = 3"));
    assert_eq!(project.get(&args).1, (0, 1), "another input");
    project.write(
        "default.nix",
        &call.replace("inherit name n", "m = n; inherit name"),
    );
    assert_eq!(project.get(&args).1, (0, 1), "another function");
    assert_eq!(project.get(&["--no-call-cache", "default.nix"]).1, (0, 1));
}

/// What one checkout stored is found in another one, which may be on another
/// machine.
#[rstest]
#[case::file(&["default.nix"], "default.nix", "{ src = ./src; }")]
#[case::named(&["default.nix"], "default.nix", "{ src = builtins.path { path = ./.; name = \"source\"; }; }")]
#[case::flake(&["path:.#x"], "flake.nix", "{ src = ./.; }")]
fn a_checkout_in_another_folder_finds_the_calls(
    project: Project,
    #[case] args: &[&str],
    #[case] file: &str,
    #[case] inputs: &str,
) {
    let call = format!(
        "(builtins.cache {inputs} ({{ src }}: derivation {{
          name = \"d\"; system = \"x\"; builder = \"b\"; inherit src; }})).drvPath"
    );
    let text = match file {
        "flake.nix" => format!("{{ outputs = _: {{ x = {call}; }}; }}"),
        _ => call,
    };
    for folder in ["one", "two"] {
        project.write(&format!("{folder}/iets.toml"), "");
        project.write(&format!("{folder}/src/a"), "a");
        project.write(&format!("{folder}/{file}"), &text);
    }
    let first = project.eval_in("one", args);
    assert_eq!(first.calls(), (0, 1), "{}", first.err);
    let lint = [&["--lint", "all=off"][..], args].concat();
    for args in [args, &lint] {
        let second = project.eval_in("two", args);
        assert_eq!((second.calls(), &second.out), ((1, 0), &first.out));
    }
}

/// The same one as outside the call, and a path joined with nothing is still
/// the input.
#[rstest]
#[case::whole("i.src", "./src")]
#[case::joined("i.src + \"\"", "./src")]
#[case::dot("i.src + \"/.\"", "./src")]
#[case::again("builtins.cache { inherit (i) src; } (i: i.src)", "./src")]
#[case::below("i.src + \"/d\"", "./src/d")]
fn a_path_input_has_one_store_path(project: Project, #[case] body: &str, #[case] same: &str) {
    project.write("src/d/x", "x");
    let copy = "path: [ \"${path}\" (builtins.toJSON path) ]";
    let call = format!("builtins.cache {{ src = ./src; }} (i: ({copy}) ({body}))");
    let want = project.get(&["-E", &format!("({copy}) {same}")]).0;
    assert_eq!(project.get(&["-E", &call]).0, want);
    let (out, (_, ran)) = project.get(&["-E", &call]);
    assert_eq!((out, ran), (want, 0), "found");
}

/// Two sets that both hold the one before, so there are 2^40 ways down to the
/// finding. It is still printed, and once.
#[rstest]
fn a_shared_input_with_a_finding_is_walked_once(project: Project) {
    project.write("dir/x", "x");
    project.write(
        "default.nix",
        r#"let
          pad = builtins.concatStringsSep "" (builtins.genList (_: "0123456789abcdef") 20);
          nodes = builtins.genList (i:
            if i == 0 then { name = pad; v = "${./dir}"; }
            else let below = builtins.elemAt nodes (i - 1); in { name = pad + toString i; l = below; r = below; }) 41;
          plan = builtins.elemAt nodes 40;
          slow = builtins.foldl' (a: b: a + b) 0 (builtins.genList (i: i) 3000000);
        in [ slow ] ++ map (j: builtins.cache { inherit j plan; } ({ plan, j }: builtins.stringLength plan.name + j))
          (builtins.genList (i: i) 8)"#,
    );
    for workers in ["1", "4"] {
        let r = project.eval(&["--no-call-cache", "--workers", workers, "default.nix"]);
        assert_eq!(r.calls(), (0, 8), "{}", r.err);
        assert_eq!(
            r.err.matches("[dir-copy-unfiltered]").count(),
            1,
            "{}",
            r.err
        );
    }
}

/// Bindings are in the order of the symbols of a run, which depends on what it
/// read before.
#[rstest]
fn the_hash_of_a_function_does_not_depend_on_what_ran_before(project: Project) {
    let call = "builtins.cache { a = 1; } ({ a, b ? 2, ... }@args:
      let zebra = a; apple = b; mango = zebra + apple; in
      rec { inherit (args) a; zoo = mango; ant = zoo + (let inner = apple; also = 1; in inner + also); })";
    project.write("one.nix", call);
    project.write(
        "two.nix",
        &format!("let mango = 1; ant = 2; zoo = 3; also = 4; apple = 5; b = 6; in {call}"),
    );
    assert_eq!(project.get(&["one.nix"]).1, (0, 1));
    assert_eq!(project.get(&["two.nix"]).1, (1, 0));
}

fn git(dir: &Path, args: &[&str]) {
    let o = (Command::new("git").arg("-C").arg(dir))
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
}

/// The blob of `src/a` is the same in each checkout. What is on disk isn't.
#[rstest]
fn checkouts_share_calls_by_what_is_on_disk(project: Project) {
    project.write("src/a", "one\ntwo\n");
    git(project.dir.path(), &["init", "-q"]);
    git(project.dir.path(), &["add", "src"]);
    git(project.dir.path(), &["commit", "-qm", "one"]);
    let clone = |name: &str, config: &str| {
        let dir = project.dir.path().join(name);
        let args = ["clone", "-q", "-c", config, ".", dir.to_str().unwrap()];
        git(project.dir.path(), &args);
        // git trusts no file that is as new as the index
        let f = (fs::File::options().write(true)).open(dir.join("src/a"));
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        f.unwrap().set_modified(hour_ago).unwrap();
        git(&dir, &["update-index", "--refresh"]);
        dir
    };
    let get = |dir: &Path| {
        let src = dir.join("src");
        let expr = format!(
            "builtins.cache {{ src = {}; }} ({{ src }}: builtins.readFile (src + \"/a\"))",
            src.display()
        );
        project.get(&["-E", &expr])
    };
    let (unix, dos) = (r#""one\ntwo\n""#, r#""one\r\ntwo\r\n""#);
    assert_eq!(get(project.dir.path()), (unix.into(), (0, 1)));
    assert_eq!(get(&clone("same", "core.autocrlf=false")).1, (1, 0));
    let other = clone("other", "core.autocrlf=true");
    assert_eq!(get(&other), (dos.into(), (0, 1)));
    git(&other, &["config", "core.autocrlf", "false"]);
    assert_eq!(get(&other), (dos.into(), (1, 0)), "git leaves the file");
}

#[rstest]
fn a_call_sees_what_is_on_disk_in_a_repository(project: Project) {
    let git = |args: &[&str]| git(project.dir.path(), args);
    project.write(".gitignore", "/cache\n*.log\n");
    project.write("src/a", "one");
    project.write("src/keep.nix", "[ ]");
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "one"]);
    let read = "{ src }: map (n: builtins.readFile (src + \"/${n}\")) (builtins.attrNames (builtins.readDir src))";
    let whole = format!("builtins.cache {{ src = ./src; }} ({read})");
    let filtered = format!(
        "builtins.cache {{ src = builtins.path {{ path = ./src; name = \"src\";
          filter = p: _: ! builtins.elem (baseNameOf p) [ \"keep.nix\" \"b.log\" ]; }}; }} ({read})"
    );
    let get = |files: &[&str], filtered_runs: bool| {
        for (expr, skip, runs) in [
            (&whole, &[][..], true),
            (&filtered, &["[ ]", "log"], filtered_runs),
        ] {
            let want: Vec<_> = files.iter().filter(|f| !skip.contains(f)).collect();
            let want = serde_json::to_string(&want).unwrap();
            let calls = if runs { (0, 1) } else { (1, 0) };
            assert_eq!(project.get(&["-E", expr]), (want.clone(), calls));
            assert_eq!(project.get(&["-E", expr]), (want, (1, 0)));
        }
    };
    get(&["one", "[ ]"], true);
    project.write("src/a", "two");
    get(&["two", "[ ]"], true);
    project.write("src/b.log", "log");
    get(&["two", "log", "[ ]"], false);
    project.write("src/c", "new");
    get(&["two", "log", "new", "[ ]"], true);

    git(&["add", "-A"]);
    git(&["commit", "-qm", "two"]);
    assert_eq!(project.get(&["-E", &whole]).1, (1, 0), "a commit");
    git(&["checkout", "-q", "HEAD~"]);
    let old = project.get(&["-E", &filtered]);
    assert_eq!(old, (r#"["one"]"#.into(), (1, 0)), "an older one");
}

/// Processes that end at the same time all store what they ran.
#[rstest]
fn runs_at_the_same_time_share_one_store(project: Project) {
    let expr = |run: u32| {
        format!(
            "map (i: builtins.cache {{ i = {run} * 100 + i; }} ({{ i }}: i * 2)) (builtins.genList (i: i) 100)"
        )
    };
    let all = |calls: (u32, u32)| {
        thread::scope(|s| {
            for run in 0..8 {
                let project = &project;
                s.spawn(move || assert_eq!(project.get(&["-E", &expr(run)]).1, calls));
            }
        });
    };
    all((0, 100));
    all((100, 0));
}

#[rstest]
fn an_equal_result_stops_a_change(project: Project) {
    project.write(
        "default.nix",
        r#"let
          words = builtins.cache { text = ./text; } ({ text }:
            builtins.filter builtins.isString (builtins.split "[ \n]+" (builtins.readFile text)));
        in builtins.cache { inherit words; } ({ words }: builtins.length words)"#,
    );
    project.write("text", "a b c");
    assert_eq!(project.get(&["default.nix"]), ("3".into(), (0, 2)));
    project.write("text", "a  b  c");
    assert_eq!(project.get(&["default.nix"]), ("3".into(), (1, 1)));
}

#[rstest]
fn an_inner_call_is_found_when_the_outer_one_runs(project: Project) {
    let nix = |n: u32| {
        format!(
            "builtins.cache {{ n = {n}; }} ({{ n }}:
               n + builtins.cache {{ m = 5; }} ({{ m }}: m * m))"
        )
    };
    project.write("default.nix", &nix(1));
    assert_eq!(project.get(&["default.nix"]), ("26".into(), (0, 2)));
    assert_eq!(project.get(&["default.nix"]), ("26".into(), (1, 0)));
    project.write("default.nix", &nix(2));
    assert_eq!(project.get(&["default.nix"]), ("27".into(), (1, 1)));
}

/// Whether something evaluated it before is not part of its hash.
#[rstest]
fn an_addressed_input_has_one_hash(project: Project) {
    let expr = |first: &str| {
        format!(
            "let pkgs = builtins.address {{ n = 1; }} ({{ n }}: {{ f = x: x + n; }});
             in {first} (builtins.cache {{ inherit pkgs; }} ({{ pkgs }}: pkgs.f 1))"
        )
    };
    let first = project.get(&["-E", &expr("builtins.seq (pkgs.f 2)")]);
    assert_eq!(first, ("2".into(), (0, 1)));
    let second = project.get(&["-E", &expr("")]);
    assert_eq!(second, ("2".into(), (1, 0)));
}

#[rstest]
#[case::variable(
    "let y = 1; in cache { } (_: [ y ])",
    "uses the variable 'y' from outside it"
)]
#[case::with(
    "with { y = 1; }; cache { } (_: x: y)",
    "uses the variable 'y' from outside it"
)]
#[case::path_literal("cache { } (_: builtins.readFile ./secret)", "reads only its inputs")]
#[case::directory("cache { } (_: builtins.readDir ./.)", "reads only its inputs")]
#[case::absolute("cache { } (_: import \"/etc/x.nix\")", "reads only its inputs")]
#[case::above(
    "cache { s = ./src; } (i: builtins.readFile (i.s + \"/../../secret\"))",
    "secret"
)]
#[case::interpolated("cache { } (_: \"${./secret}\")", "reads only its inputs")]
#[case::taken_by_another_call(
    "seq (cache { s = ./src; } (i: builtins.readFile (i.s + \"/up.nix\"))) (cache { } (_: \"${./src}\"))",
    "reads only its inputs"
)]
#[case::search_path("cache { } (_: <x>)", "only an impure evaluation has")]
#[case::time("cache { } (_: builtins.currentTime)", "'currentTime' missing")]
#[case::folded_time("cache { } (_: __currentTime)", "only an impure evaluation has")]
#[case::store_path(
    "cache { } (_: builtins.storePath \"/nix/store/x\")",
    "not allowed in a cached"
)]
#[case::fetch("cache { } (_: builtins.fetchurl \"https://example.org\")", "sha256")]
#[case::flake(
    "cache { } (_: builtins.getFlake (toString ./.))",
    "not allowed in a cached call"
)]
#[case::unknown_store_path(
    "cache { } (_: builtins.pathExists \"/nix/store/00000000000000000000000000000000-x\")",
    "reads only its inputs"
)]
#[case::imported(
    "cache { s = ./src; } (i: import (i.s + \"/up.nix\"))",
    "reads only its inputs"
)]
#[case::address(
    "(address { } (_: { v = builtins.readFile ./secret; })).v",
    "reads only its"
)]
fn a_call_reads_only_its_inputs(project: Project, #[case] expr: &str, #[case] why: &str) {
    project.write("secret", "secret");
    project.write("src/up.nix", "builtins.readFile ../secret");
    let expr = format!("let inherit (builtins) address cache seq; in {expr}");
    let args = ["--impure", "-I", "x=/x", "-E", &expr];
    // twice: a refusal is not stored either
    for _ in 0..2 {
        let err = project.fails(&args);
        assert!(err.contains(why), "{err}");
    }
}

#[rstest]
#[case("builtins.getEnv \"IETS_CALL_TEST\"", "\"\"")]
#[case("builtins.pathExists \"/\"", "false")]
#[case("builtins ? currentSystem", "false")]
#[case("builtins.nixPath", "[]")]
#[case("__curPos", "null")]
#[case("builtins.unsafeGetAttrPos \"a\" { a = 1; }", "null")]
fn what_a_run_decides_is_hidden(project: Project, #[case] body: &str, #[case] want: &str) {
    let expr = format!("builtins.cache {{ }} (_: {body})");
    let args = ["--impure", "-I", "x=/x", "-E", &expr];
    assert_eq!(project.get(&args).0, want);
}

#[rstest]
#[case::input("cache { a = [ (x: x) ]; } (_: 1)", "a function has no content")]
#[case::result("cache { } (_: { a = x: x; })", "a function has no content")]
#[case::flake("cache { f._type = \"flake\"; } (_: 1)", "pass its 'outPath'")]
#[case::other_out_path(
    "let d = derivation { name = \"d\"; system = \"x\"; builder = \"b\"; }; in
     cache { d = d // { outPath = \"${d}/lib\"; }; } (i: \"${i.d}\")",
    "whose 'outPath' was replaced"
)]
#[case::addressed_result(
    "cache { } (_: [ (builtins.address { } (_: { a = 1; })) ])",
    "holds a result of 'builtins.address'"
)]
#[case::cycle("let a = { b = a; }; in cache { inherit a; } (_: 1)", "stack overflow")]
fn a_value_without_a_hash_is_refused(project: Project, #[case] expr: &str, #[case] why: &str) {
    let expr = format!("let inherit (builtins) address cache; in {expr}");
    let err = project.fails(&["-E", &expr]);
    assert!(err.contains(why), "{err}");
    let err = project.fails(&["--no-call-cache", "-E", &expr]);
    assert!(err.contains(why), "{err}");
}

/// Every kind of value a call can take and give, with a derivation of two
/// outputs, a path and a string with context among them.
const VALUES: &str = r#"
let
  drv = name: more: derivation ({
    inherit name; system = "x"; builder = "/b"; outputs = [ "out" "dev" ];
  } // more);
  lib = drv "lib" { };
  body = { lib, src, data }: let
    app = derivation { name = "app"; system = "x"; builder = "/b"; inherit src; dep = lib.dev; all = lib.drvPath; };
  in {
    inherit data;
    drv = app.drvPath;
    out = "${app}/bin";
    paths = map (o: "${lib.${o}}") lib.outputs;
    file = builtins.readFile (src + "/file");
    script = builtins.toFile "script" "run ${src}";
  };
  data = { big = 9007199254740993; f = 1.5; n = null; t = true; l = [ [ ] { } "" ]; s = "é\n"; };
  inputs = { inherit lib data; src = ./src; };
  show = r: r // { context = builtins.mapAttrs (_: builtins.getContext) { inherit (r) drv out script; }; };
  after = r: (derivation { name = "after"; system = "x"; builder = "/b"; dep = r.out; script = r.script; }).drvPath;
in {
  plain = let r = body inputs; in { show = show r; after = after r; };
  call = let r = builtins.cache inputs BODY; in { show = show r; after = after r; };
}
"#;

#[rstest]
fn a_call_gives_what_an_ordinary_evaluation_does(project: Project) {
    let start = VALUES.find("{ lib, src").unwrap();
    let end = VALUES.find("  data = {").unwrap();
    let body = VALUES[start..end].trim_end().trim_end_matches(';');
    project.write("default.nix", &VALUES.replace("BODY", &format!("({body})")));
    project.write("src/file", "text");
    let plain = project.get(&["default.nix", "-A", "plain"]).0;
    for workers in ["1", "4"] {
        let args = ["--workers", workers, "default.nix", "-A", "call"];
        let (out, calls) = project.get(&args);
        assert_eq!(out, plain, "with {workers} workers");
        assert_eq!(calls.0 + calls.1, 1);
    }
    assert_eq!(project.get(&["default.nix", "-A", "call"]).1, (1, 0));
}

#[rstest]
fn a_derivation_is_what_import_of_its_drv_gives(project: Project) {
    let expr = r#"
      let
        d = derivation { name = "d"; system = "x"; builder = "/b"; outputs = [ "out" "dev" ]; };
        d' = d // { meta = { }; override = x: x; dev = d.dev // { outputSpecified = true; }; };
        get = builtins.cache { d = d'; dev = d'.dev; } ({ d, dev }: {
          names = map builtins.attrNames [ d dev ];
          paths = [ "${d}" "${d.dev}" "${dev}" ];
          inherit (dev) outputName;
          inherit d;
        });
      in get // { d = get.d.dev.outPath; same = get.paths == [ "${d}" "${d.dev}" "${d.dev}" ]; }"#;
    let first = project.get(&["-E", expr]);
    assert_eq!(first.1, (0, 1));
    let v: serde_json::Value = serde_json::from_str(&first.0).unwrap();
    let names = [
        "all",
        "dev",
        "drvPath",
        "name",
        "out",
        "outPath",
        "outputName",
        "outputs",
    ];
    let mut names: Vec<_> = names.into_iter().chain(["type"]).collect();
    assert_eq!(v["names"][0], serde_json::json!(names));
    names.insert(7, "outputSpecified");
    assert_eq!(v["names"][1], serde_json::json!(names));
    assert_eq!(v["outputName"], "dev");
    assert_eq!(v["same"], true);
    assert_eq!(v["d"], v["paths"][1]);
    assert_eq!(project.get(&["-E", expr]), (first.0, (1, 0)));
}

/// A result names files that only its call made. A run that finds the result
/// makes them when it reads one.
#[rstest]
fn a_file_that_a_found_call_made_can_be_read(project: Project) {
    project.write("src/sub/x.nix", "42");
    project.write("src/skip", "");
    project.write(
        "default.nix",
        r#"let
          file = builtins.cache { n = 1; } ({ n }: builtins.toFile "f" "n ${toString n}");
          tree = builtins.cache { src = ./src; } ({ src }: builtins.path {
            path = src; name = "tree"; filter = path: _: baseNameOf path != "skip";
          });
          outer = builtins.cache { inherit file; } ({ file }: { text = builtins.readFile file; inherit file; });
        in {
          file = builtins.readFile file;
          tree = [ (import "${tree}/sub/x.nix") (builtins.attrNames (builtins.readDir tree)) ];
          outer = [ outer.text (builtins.readFile outer.file) ];
        }"#,
    );
    let want = r#"{"file":"n 1","outer":["n 1","n 1"],"tree":[42,["sub"]]}"#;
    assert_eq!(project.get(&["default.nix"]), (want.into(), (0, 3)));
    let (out, (found, _)) = project.get(&["default.nix"]);
    assert_eq!((&*out, found), (want, 3));
}

#[rstest]
fn a_call_that_prints_runs_every_time(project: Project) {
    let expr = "builtins.cache { } (_: builtins.trace \"hello\" (builtins.warn \"careful\" 1))";
    for _ in 0..2 {
        let r = project.eval(&["-E", expr]);
        assert_eq!((&*r.out, r.calls()), ("1", (0, 1)));
        assert!(r.err.contains("trace: hello"), "{}", r.err);
        assert!(r.err.contains("careful"), "{}", r.err);
    }
}

/// A path that ordinary code gives to a sealed function is read as that code
/// would read it, and the other way round.
#[rstest]
fn a_path_is_read_as_the_code_it_comes_from(project: Project) {
    project.write(
        "lib/default.nix",
        "{ load = p: import p; own = ./own.nix; }",
    );
    project.write("lib/own.nix", "builtins.readFile ../lib/data");
    project.write("lib/data", "of lib");
    project.write("mine.nix", "builtins.readFile ./data");
    project.write("data", "mine");
    project.write(
        "default.nix",
        "let lib = builtins.address { src = ./lib; } ({ src }: import src);
         in [ (lib.load ./mine.nix) (import lib.own) ]",
    );
    let r = project.eval(&["default.nix"]);
    assert!(!r.ok, "`../lib` is above the input: {}", r.out);
    project.write("lib/own.nix", "builtins.readFile ./data");
    assert_eq!(project.get(&["default.nix"]).0, r#"["mine","of lib"]"#);
}

#[rstest]
fn many_calls_on_many_workers_agree_with_one(project: Project) {
    project.write(
        "default.nix",
        r#"let
          pkgs = builtins.address { n = 7; } ({ n }: {
            mk = name: dep: derivation { inherit name dep; system = "x"; builder = "/b"; k = toString n; };
          });
          chain = i: if i == 0 then null else builtins.cache { inherit pkgs i; dep = chain (i / 2); }
            ({ pkgs, i, dep }: pkgs.mk "d${toString i}" dep);
        in map (i: (chain i).drvPath) (builtins.genList (i: i + 1) 200)"#,
    );
    let one = project
        .get(&["--workers", "1", "--no-call-cache", "default.nix"])
        .0;
    for workers in ["4", "4", "1"] {
        assert_eq!(project.get(&["--workers", workers, "default.nix"]).0, one);
    }
    assert_eq!(project.get(&["default.nix"]).1, (200, 0));
}

/// The first run only evaluates, so the `.drv` files and the source that the
/// entry refers to are nowhere when the second one builds.
#[test]
fn a_found_derivation_builds() {
    let s = store!();
    s.write("src/file", "text");
    s.write(
        "default.nix",
        r#"let
          run = name: script: args: derivation (args // {
            inherit name; system = "@SYSTEM@"; builder = "@SHELL@"; args = [ "-c" script ];
          });
          lib = builtins.cache { src = ./src; } ({ src }: derivation {
            name = "lib"; system = "@SYSTEM@"; builder = "@SHELL@"; inherit src;
            args = [ "-c" "read -r x < $src/file || true; echo \"lib $x\" > $out" ];
          });
        in {
          outer = run "outer" "read -r x < $lib; echo \"outer $x\" > $out" { inherit lib; };
          read = builtins.readFile lib;
        }"#,
    );
    let run = |args: &[&str]| {
        let o = (s.iets().args(args))
            .args(["--no-tracing-cache", "--timings"])
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", stderr(&o));
        (stdout(&o), stderr(&o))
    };
    let want = run(&[
        "eval",
        "--no-call-cache",
        "--raw",
        "default.nix",
        "-A",
        "outer.drvPath",
    ])
    .0;
    for calls in ["calls: 0 found, 1 run", "calls: 1 found, 0 run"] {
        let (drv, err) = run(&["eval", "--raw", "default.nix", "-A", "outer.drvPath"]);
        assert_eq!(drv, want);
        assert!(err.contains(calls), "{err}");
    }
    for _ in 0..2 {
        let (out, err) = run(&["build", "--builder", "daemon", "default.nix", "-A", "outer"]);
        assert!(err.contains("calls: 1 found"), "{err}");
        assert_eq!(fs::read_to_string(out.trim()).unwrap(), "outer lib text\n");
    }
    assert_eq!(
        run(&["eval", "--raw", "default.nix", "-A", "read"]).0,
        "lib text"
    );
}
