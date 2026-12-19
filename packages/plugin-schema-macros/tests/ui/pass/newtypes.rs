bmux_plugin_schema_macros::schema_inline!(
    r#"
plugin p version 1;

capability I_READ = p.i.read;

@capability(I_READ)
interface i {
    /// Identifies a run.
    newtype run-id = string;
    newtype task-id = u64;
    newtype stamp = u128;
    newtype ratio = f32;
    newtype tag = char;
    newtype flag = bool;
    newtype key = uuid;
    newtype schema = json;

    record run {
        id: run-id,
        task: task-id,
        @default(3) retries: task-id,
        @default("main") branch: run-id,
        @default(1) at: stamp,
        @default(1) ratio: ratio,
        @default("x") tag: tag,
        flag: flag,
        key: key?,
        schema: schema,
        by-task: map<task-id, run-id>,
        by-run: map<run-id, task-id>,
    }

    query get(id: run-id) -> run;
}
"#
);

use std::collections::BTreeMap;

fn main() {
    let id = i::RunId::from("r1");
    assert_eq!(i::RunId::new("r1"), id);
    assert_eq!(i::RunId::new(String::from("r1")), id);
    assert_eq!(id.as_str(), "r1");
    assert_eq!(id.to_string(), "r1");
    assert_eq!(String::from(id.clone()), "r1");
    let task = i::TaskId::new(4);
    assert_eq!(task.get(), 4);
    assert_eq!(u64::from(task), 4);
    assert_eq!(i::Stamp::default().get().get(), 0);
    let mut by_run = BTreeMap::new();
    by_run.insert(id.clone(), task);
    // Maps keyed by a string newtype read with `&str`.
    assert_eq!(by_run.get("r1"), Some(&task));

    // The wire form is exactly the inner type's.
    assert_eq!(serde_json::to_string(&id).unwrap(), "\"r1\"");
    assert_eq!(serde_json::to_string(&task).unwrap(), "4");
    assert_eq!(
        bmux_codec::to_vec(&id).unwrap(),
        bmux_codec::to_vec(&"r1".to_string()).unwrap()
    );
    assert_eq!(
        bmux_codec::to_vec(&task).unwrap(),
        bmux_codec::to_vec(&4_u64).unwrap()
    );

    // Absent fields decode as the inner type's default or the literal.
    let run: i::Run = serde_json::from_str(
        r#"{"id": "r1", "task": 4, "flag": true, "schema": {"type": "object"}, "by_task": {"5": "r2"}}"#,
    )
    .unwrap();
    assert_eq!(run.id, id);
    assert_eq!(run.retries, i::TaskId(3));
    assert_eq!(run.branch.as_str(), "main");
    assert_eq!(run.at.get().get(), 1);
    assert!((run.ratio.get() - 1.0).abs() < f32::EPSILON);
    assert_eq!(run.tag.get(), 'x');
    assert!(run.flag.get());
    assert!(run.key.is_none());
    assert_eq!(run.schema.get()["type"], "object");
    assert_eq!(run.by_task[&i::TaskId(5)].as_str(), "r2");
    let _ = i::Key::default().to_string();
}
