use std::process::Command;
use std::sync::Barrier;
use tailpipe::config::Config;

#[test]
fn concurrent_unforced_init_creates_one_complete_config() {
    let id = hex::encode(tailpipe::auth::random_bytes::<8>());
    let dir = std::env::temp_dir().join(format!("tailpipe-cli-init-{id}"));
    std::fs::create_dir(&dir).unwrap();
    let config = dir.join("tailpipe.toml");
    let legacy = dir.join("tailpipe.toml.new");
    std::fs::write(&legacy, b"previous file").unwrap();
    let init = |root: &str, force: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tailpipe-cli"));
        command.arg("--config").arg(&config).args(["init", "--root", root]);
        if force {
            command.arg("--force");
        }
        command.output().unwrap()
    };

    let start = Barrier::new(8);
    let results = std::thread::scope(|scope| {
        let processes: Vec<_> = (0..8)
            .map(|i| {
                let (start, init) = (&start, &init);
                scope.spawn(move || {
                    let root = format!("share-{i}");
                    start.wait();
                    let output = init(&root, false);
                    (root, output)
                })
            })
            .collect();
        processes.into_iter().map(|p| p.join().unwrap()).collect::<Vec<_>>()
    });
    let successes: Vec<_> = results.iter().filter(|(_, output)| output.status.success()).collect();
    assert_eq!(successes.len(), 1, "{results:?}");
    assert_eq!(Config::load(&config).unwrap().server.root, successes[0].0);
    for (_, failed) in results.iter().filter(|(_, output)| !output.status.success()) {
        assert!(String::from_utf8_lossy(&failed.stderr).contains("already exists"), "{failed:?}");
    }
    let first = std::fs::read(&config).unwrap();
    assert!(!init("another-share", false).status.success());
    assert_eq!(std::fs::read(&config).unwrap(), first);
    assert!(init("forced-share", true).status.success());
    assert_eq!(Config::load(&config).unwrap().server.root, "forced-share");
    assert_eq!(std::fs::read(&legacy).unwrap(), b"previous file");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
    std::fs::remove_dir_all(&dir).unwrap();
}
