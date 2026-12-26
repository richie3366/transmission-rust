use tr_base::history::RecentHistory;
use tr_base::mime::mime_type_for_filename;

#[test]
fn recent_history() {
    let mut history = RecentHistory::<60>::default();
    history.add(10000, 1);
    assert_eq!(0, history.count(12000, 1000));
    assert_eq!(1, history.count(12000, 3000));
    assert_eq!(1, history.count(12000, 5000));
    history.add(20000, 1);
    assert_eq!(0, history.count(22000, 1000));
    assert_eq!(1, history.count(22000, 3000));
    assert_eq!(2, history.count(22000, 15000));
    assert_eq!(2, history.count(22000, 20000));
}

#[test]
fn mime_types() {
    let tests = [
        ("music.flac", "audio/x-flac"),
        ("music.FLAC", "audio/x-flac"),
        (".avi", "video/x-msvideo"),
        ("/path/to/FILENAME.AVI", "video/x-msvideo"),
        ("movie.mp4", "video/mp4"),
        ("model.x_t", "model/vnd.parasolid.transmit.text"),
        ("music.ajoijfeisfe", "application/octet-stream"),
        ("README", "application/octet-stream"),
    ];
    for (name, expected) in tests {
        assert_eq!(expected, mime_type_for_filename(name), "{name}");
    }
}
