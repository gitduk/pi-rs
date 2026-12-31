use super::scripts::{ANSWER_CAP, ScriptEnv, key_of, run_once};
use super::*;

// A script that stopped printing blanks its cell: its condition went away, and
// the word it said before would otherwise stand there for the rest of the
// session. Only a run that never answered keeps what it said last time.
#[test]
fn a_silent_script_clears_its_cell() {
    use pi_store::statusline::{Item, parse};

    let layout =
        parse(r#"{"lines":[{"left":[{"script":{"command":"printf '%swt' 2","every":30}}]}]}"#)
            .expect("a layout");
    let session = std::path::Path::new("/nowhere");
    let script = match &layout.lines[0].left[0] {
        Item::Script(s) => s,
        other => panic!("not a script: {other:?}"),
    };
    let key = key_of(script, session);
    let mut scripts = Scripts::new();

    assert_eq!(
        scripts.shown(script, session),
        script.waiting(),
        "no answer yet is the placeholder"
    );
    scripts.land(key.clone(), Some("2wt".into()));
    assert_eq!(scripts.shown(script, session), "2wt");

    scripts.land(key.clone(), Some(String::new()));
    assert_eq!(scripts.shown(script, session), "", "the stale count went");

    scripts.land(key.clone(), Some("3wt".into()));
    scripts.land(key, None);
    assert_eq!(scripts.shown(script, session), "3wt", "a lost run keeps it");
}

// The three outcomes a run can land in, read off the shell that produces them:
// a line is drawn, printing nothing blanks the cell whatever the exit status,
// and a run that reaches its deadline keeps its previous answer.
#[tokio::test]
async fn a_run_reads_its_silence_as_nothing_to_say() {
    use pi_store::statusline::Runnable;
    use std::time::Duration;

    let env = || ScriptEnv {
        session: "/nowhere".into(),
        width: 80,
        facts: "{}".into(),
    };
    let run = |line: &str| Runnable::Shell(line.to_string());
    let deadline = Duration::from_secs(10);

    assert_eq!(
        run_once(run("printf 2wt"), deadline, env())
            .await
            .as_deref(),
        Some("2wt")
    );
    let blank_at_cap = format!("printf '%{ANSWER_CAP}s' ''");
    let newline_after_cap = format!("printf '%{ANSWER_CAP}s\\n' ''");
    for silent in [
        "false",
        r"printf '\033[31m '",
        &blank_at_cap,
        &newline_after_cap,
    ] {
        assert_eq!(
            run_once(run(silent), deadline, env()).await.as_deref(),
            Some("")
        );
    }
    let text_after_cap = format!("printf '%{ANSWER_CAP}sOK\\n' ''");
    assert_eq!(run_once(run(&text_after_cap), deadline, env()).await, None);
    assert_eq!(
        run_once(run("exec sleep 30"), Duration::from_millis(200), env()).await,
        None
    );
}
