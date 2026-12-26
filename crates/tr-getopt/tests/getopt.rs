use tr_getopt::{Arg, Opt, Parsed, Parser, usage, wants_help};

const fn opt(
    id: char,
    long: &'static str,
    short: &'static str,
    arg: Arg,
    description: &'static str,
) -> Opt<char> {
    Opt {
        id,
        long,
        short,
        description,
        arg,
    }
}

const OPTIONS: [Opt<char>; 8] = [
    opt(
        'p',
        "private",
        "p",
        Arg::None,
        "Allow this torrent to only be used with the specified tracker(s)",
    ),
    opt(
        'o',
        "outfile",
        "o",
        Arg::Required("<file>"),
        "Save the generated .torrent to this filename",
    ),
    opt(
        's',
        "piecesize",
        "s",
        Arg::Required("<size in KiB>"),
        "Set how many KiB each piece should be, overriding the preferred default",
    ),
    opt(
        'c',
        "comment",
        "c",
        Arg::Required("<comment>"),
        "Add a comment",
    ),
    opt(
        't',
        "tracker",
        "t",
        Arg::Required("<url>"),
        "Add a tracker's announce URL",
    ),
    opt('q', "pooka", "pk", Arg::None, "Pooka"),
    opt(
        'V',
        "version",
        "V",
        Arg::None,
        "Show version number and exit",
    ),
    opt(
        'S',
        "sequential-download",
        "seq",
        Arg::Optional("<piece>"),
        "Download the torrent sequentially",
    ),
];

#[test]
fn parses_arguments() {
    use Parsed::{MissingArgument, Option as Found, Unknown};
    let tests: [(&[&str], &[Parsed<'_, char>]); 22] = [
        (&[], &[]),
        (&["-p"], &[Found('p', None)]),
        (&["--private"], &[Found('p', None)]),
        (&["-o", "/tmp/out"], &[Found('o', Some("/tmp/out"))]),
        (&["--outfile", "/tmp/out"], &[Found('o', Some("/tmp/out"))]),
        (&["-o=/tmp/out"], &[Found('o', Some("/tmp/out"))]),
        (&["-o/tmp/out"], &[Found('o', Some("/tmp/out"))]),
        (&["--outfile=/tmp/out"], &[Found('o', Some("/tmp/out"))]),
        (&["--outfile="], &[Found('o', Some(""))]),
        (&["-z"], &[Unknown("-z")]),
        (&["file", "--"], &[Unknown("file"), Unknown("--")]),
        (&["--private=yes"], &[Unknown("--private=yes")]),
        (&["-o"], &[MissingArgument]),
        (&["-o", "-p"], &[MissingArgument, Found('p', None)]),
        (
            &["--piecesize=4", "-c", "hello world", "-p", "--tracker=foo"],
            &[
                Found('s', Some("4")),
                Found('c', Some("hello world")),
                Found('p', None),
                Found('t', Some("foo")),
            ],
        ),
        (&["-pk"], &[Found('q', None)]),
        (&["-seq", "12"], &[Found('S', Some("12"))]),
        (&["-seq=12"], &[Found('S', Some("12"))]),
        (&["--sequential-download=12"], &[Found('S', Some("12"))]),
        (&["-seq"], &[Found('S', None)]),
        (&["-seq", "-p"], &[Found('S', None), Found('p', None)]),
        (
            &["--sequential-download", "-p"],
            &[Found('S', None), Found('p', None)],
        ),
    ];

    for (args, expected) in tests {
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        let actual: Vec<_> = Parser::new(&OPTIONS, &args).collect();
        assert_eq!(expected, actual, "{args:?}");
    }
}

#[test]
fn help_can_be_anywhere() {
    let args = |list: &[&str]| -> Vec<String> { list.iter().map(ToString::to_string).collect() };
    assert!(wants_help(&args(&["-h"])));
    assert!(wants_help(&args(&["-o", "--help"])));
    assert!(!wants_help(&args(&["-help"])));
}

#[test]
fn help_page_matches_the_cpp_version() {
    // printed by the C++ `tr_getopt_usage()` for transmission-create
    let expected = include_str!("transmission-create-help.txt");
    let options = [
        opt(
            'p',
            "private",
            "p",
            Arg::None,
            "Allow this torrent to only be used with the specified tracker(s)",
        ),
        opt(
            'r',
            "source",
            "r",
            Arg::Required("<source>"),
            "Set the source for private trackers",
        ),
        opt(
            'o',
            "outfile",
            "o",
            Arg::Required("<file>"),
            "Save the generated .torrent to this filename",
        ),
        opt(
            's',
            "piecesize",
            "s",
            Arg::Required("<KiB>"),
            "Set the piece size in KiB, overriding the preferred default",
        ),
        opt(
            'c',
            "comment",
            "c",
            Arg::Required("<comment>"),
            "Add a comment",
        ),
        opt(
            't',
            "tracker",
            "t",
            Arg::Required("<url>"),
            "Add a tracker's announce URL",
        ),
        opt(
            'w',
            "webseed",
            "w",
            Arg::Required("<url>"),
            "Add a webseed URL",
        ),
        opt(
            'x',
            "anonymize",
            "",
            Arg::None,
            "Omit \"Creation date\" and \"Created by\" info",
        ),
        opt(
            'V',
            "version",
            "V",
            Arg::None,
            "Show version number and exit",
        ),
    ];
    assert_eq!(
        expected,
        usage(expected.split("\n\nOptions:").next().unwrap(), &options)
    );
}
