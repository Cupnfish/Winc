//! 语言服务器交互消息的解码测试。

use super::*;

/// Windows 主机上的服务器常以小写盘符和 `%3A` 写 URI，编辑须落在以大写盘符打开的文档上。
#[test]
fn edits_from_a_windows_host_target_the_open_document() {
    let given = "file:///c%3A/work/a.rs";
    let json = format!(r#"{{"changes":{{"{given}":[]}}}}"#);
    let edit = workspace_edit(Value::parse(&json).unwrap(), true).unwrap();
    let path = b"/C:/work/a.rs";
    assert_eq!(Some(&edit.documents[0].uri), crate::path_uri(path).as_ref());
    assert_eq!(crate::uri_path(given).as_deref(), Some(&path[..]));
}

/// 同时覆盖由 URI 索引和携带版本的两种工作区修改。
#[test]
fn workspace_edits_preserve_versions_and_resources() {
    let value = Value::parse(
        r#"{"changes":{"file:///tmp/a%20b.rs":[{"range":{"start":{"line":1,"character":2},"end":{"line":1,"character":3}},"newText":"中"}]}}"#,
    ).unwrap();
    let edit = workspace_edit(value, false).unwrap();
    assert_eq!(edit.documents[0].uri, "file:///tmp/a%20b.rs");
    assert_eq!(edit.documents[0].edits[0].new_text, "中");
    let value = Value::parse(
        r#"{"documentChanges":[{"textDocument":{"uri":"file:///tmp/a.rs","version":3},"edits":[]},{"kind":"rename","oldUri":"file:///tmp/a.rs","newUri":"file:///tmp/b.rs"}]}"#,
    ).unwrap();
    let edit = workspace_edit(value, false).unwrap();
    assert_eq!(edit.documents[0].version, Some(3));
    assert!(edit.resource_operations);

    // gopls 在未跟踪版本或未打开文件上发送 `version: 0`，且部分服务器可能同时附带 `documentChanges: null`。
    let value = Value::parse(
        r#"{"documentChanges":[{"textDocument":{"uri":"file:///tmp/main.go","version":0},"edits":[]}]}"#,
    )
    .unwrap();
    let edit = workspace_edit(value, false).unwrap();
    assert_eq!(edit.documents[0].version, None);

    let value = Value::parse(
        r#"{"documentChanges":null,"changes":{"file:///tmp/main.go":[{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}},"newText":"x"}]}}"#,
    )
    .unwrap();
    let edit = workspace_edit(value, false).unwrap();
    assert_eq!(edit.documents.len(), 1);
    assert_eq!(edit.documents[0].edits[0].new_text, "x");
}

/// `"edit": null` 按缺失处理且不丢弃整份列表。`source.fixAll` 必须带明确的 `kind`，保存时应用的
/// 操作必须类别相符，且不能执行未授权的命令。
#[test]
fn code_actions_handle_null_edit_and_require_explicit_fix_all_kind() {
    let value = Value::parse(
        r#"[
            {"title":"Unrelated","edit":{"changes":{"file:///tmp/a.rs":[{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":1}},"newText":"x"}]}}},
            {"title":"Resolve later","kind":"source.fixAll.lint","edit":null,"data":1},
            {"title":"Command only","kind":"quickfix","edit":null,"command":{"title":"Run","command":"demo.run"}},
            {"title":"Sort by command","kind":"source.organizeImports","command":{"title":"Sort","command":"demo.sort"}}
        ]"#,
    )
    .unwrap();
    let actions = code_actions(value, false).unwrap();
    assert_eq!(actions.len(), 4);
    assert!(!actions[0].can_apply_within("source.fixAll", true, |_| false));
    assert!(actions[1].edit.is_none());
    assert!(actions[1].needs_resolve());
    assert!(actions[1].can_apply_within("source.fixAll", true, |_| false));
    assert!(!actions[1].can_apply_within("source.fixAll", false, |_| false));
    assert!(actions[2].edit.is_none());
    assert_eq!(actions[2].command.as_ref().unwrap().name, "demo.run");
    // 未授权命令时，不采用仅返回命令的整理导入操作。
    assert!(
        !(actions.iter()).any(|a| a.can_apply_within("source.organizeImports", true, |_| false))
    );
}

/// 跨文件的向下调用容易把调用点行号误用于被调用者文件；反方向则要用返回项的文件。
#[test]
fn call_sites_stay_in_the_callers_document() {
    let span = r#"{"start":{"line":2,"character":0},"end":{"line":2,"character":4}}"#;
    let root = format!(r#"[{{"name":"main","uri":"file:///a.rs","range":{span}}}]"#);
    let roots = call_items(Value::parse(&root).unwrap(), None).unwrap();
    let item = format!(r#"{{"name":"draw","uri":"file:///b.rs","range":{span},"data":42}}"#);
    for (incoming, field, uri) in [
        (true, "from", "file:///b.rs"),
        (false, "to", "file:///a.rs"),
    ] {
        let edge = format!(
            r#"[{{"{field}":{item},"fromRanges":[{{"start":{{"line":8,"character":4}},"end":{{"line":8,"character":8}}}},{span}]}}]"#
        );
        let edges = call_items(Value::parse(&edge).unwrap(), Some(incoming)).unwrap();
        let targets: Vec<_> = edges[0].targets(Some(&roots[0]), incoming).collect();
        assert_eq!(edges[0].original, item);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].uri, uri);
        assert_eq!(targets[0].selection.start.line, 8);
    }
}

/// 可运行项保留 cargo 参数、工作目录和环境变量；没有位置的项与未知类别略过。
#[test]
fn runnables_keep_cargo_args_and_skip_items_without_location() {
    let value = Value::parse(
        r#"[
            {"label":"run bin demo","kind":"cargo","location":{"targetUri":"file:///tmp/demo/src/main.rs","targetRange":{"start":{"line":0,"character":0},"end":{"line":2,"character":1}},"targetSelectionRange":{"start":{"line":0,"character":3},"end":{"line":0,"character":7}}},"args":{"cargoArgs":["run","--package","demo","--bin","demo"],"executableArgs":[],"cwd":"/tmp/demo","workspaceRoot":"/tmp/demo","environment":{"B":"2","A":"1"}}},
            {"label":"cargo test -p demo","kind":"cargo","args":{"cargoArgs":["test","--package","demo"],"executableArgs":[],"cwd":"/tmp/demo"}},
            {"label":"run shell","kind":"shell","location":{"targetUri":"file:///tmp/demo/src/main.rs","targetSelectionRange":{"start":{"line":5,"character":0},"end":{"line":5,"character":2}}},"args":{"program":"sh","args":["-c","echo hi"],"cwd":"/tmp/demo","environment":{}}},
            {"label":"unknown","kind":"other","location":{"targetUri":"file:///tmp/demo/src/main.rs","targetRange":{"start":{"line":1,"character":0},"end":{"line":1,"character":1}}},"args":{}}
        ]"#,
    )
    .unwrap();
    let items = runnables(value).unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].label, "run bin demo");
    assert_eq!(items[0].uri, "file:///tmp/demo/src/main.rs");
    assert_eq!(items[0].line, 0);
    assert_eq!(
        items[0].args,
        RunnableArgs::Cargo {
            cargo_args: vec![
                "run".into(),
                "--package".into(),
                "demo".into(),
                "--bin".into(),
                "demo".into(),
            ],
            executable_args: Vec::new(),
            cwd: Some("/tmp/demo".into()),
            override_cargo: None,
            environment: vec![("A".into(), "1".into()), ("B".into(), "2".into())],
        }
    );
    assert_eq!(items[1].line, 5);
    assert!(
        matches!(&items[1].args, RunnableArgs::Shell { program, args, .. } if program == "sh" && args == &["-c", "echo hi"])
    );
}

/// 服务器的 `experimental.runnables` 声明打开可运行项请求。
#[test]
fn experimental_runnables_capability_is_recognized() {
    let caps = Value::parse(r#"{"experimental":{"runnables":{"kinds":["cargo"]}}}"#).unwrap();
    assert!(options(caps, |_| false).runnables);
    let empty = Value::parse(r#"{"experimental":{}}"#).unwrap();
    assert!(!options(empty, |_| false).runnables);
    let none = Value::parse(r#"{}"#).unwrap();
    assert!(!options(none, |_| false).runnables);
}
