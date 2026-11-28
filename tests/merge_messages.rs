mod support;

use devmil_git::merge::{
    merge_arguments_with_message, merge_message_arguments, merge_message_input, MergeMode,
    MergeSourceName,
};
use devmil_git::types::ObjectId;
use support::{run_argv, succeeded, Fixture};

/// Two repositories with the same history: `main` and a diverged `topic`, also as a
/// remote-tracking branch and a tag.
fn diverged(name: &str) -> (Fixture, ObjectId) {
    let fixture = Fixture::new(name);
    fixture.git(&["switch", "-q", "-c", "topic"]);
    fixture.commit_file("topic.txt", b"topic\n", "topic");
    let topic = ObjectId::parse(fixture.git(&["rev-parse", "topic"]).trim()).unwrap();
    fixture.git(&["update-ref", "refs/remotes/origin/topic", topic.as_str()]);
    fixture.git(&["tag", "v1", topic.as_str()]);
    fixture.git(&["switch", "-q", "main"]);
    fixture.commit_file("main.txt", b"main\n", "main");
    (fixture, topic)
}

fn message_for(fixture: &Fixture, commit: &ObjectId, source: MergeSourceName<'_>) -> String {
    let mut result = run_argv(
        &fixture.repo(),
        &merge_message_arguments(),
        &[],
        Some(merge_message_input(commit, source).unwrap()),
    );
    assert!(succeeded(&result));
    String::from_utf8(result.stdout.take_bytes()).unwrap()
}

#[test]
fn merging_the_object_id_keeps_the_message_git_merge_writes_for_the_name() {
    for (source, name, branch, log) in [
        (MergeSourceName::Branch("topic"), "topic", "main", false),
        (
            MergeSourceName::RemoteTrackingBranch("origin/topic"),
            "origin/topic",
            "main",
            false,
        ),
        (MergeSourceName::Tag("v1"), "v1", "main", false),
        (MergeSourceName::Branch("topic"), "topic", "side", false),
        (MergeSourceName::Branch("topic"), "topic", "main", true),
    ] {
        let (named, _) = diverged("merge-message-named");
        let (pinned, topic) = diverged("merge-message-pinned");
        for fixture in [&named, &pinned] {
            fixture.git(&["switch", "-q", "-C", branch]);
            if log {
                fixture.git(&["config", "merge.log", "true"]);
            }
        }
        named.git(&["merge", "-q", "--no-edit", "--no-ff", name]);
        let message = message_for(&pinned, &topic, source);
        let merged = run_argv(
            &pinned.repo(),
            &merge_arguments_with_message(&topic, MergeMode::NoFastForward, &message),
            &[],
            None,
        );
        assert!(succeeded(&merged));
        assert_eq!(
            pinned.git(&["log", "-1", "--format=%B"]),
            named.git(&["log", "-1", "--format=%B"]),
            "{name} into {branch}"
        );
        assert_eq!(pinned.git(&["rev-parse", "HEAD^2"]).trim(), topic.as_str());
    }
}
