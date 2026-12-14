use bbt_domain::{DownloadGate, parse_download_gate};

const BUTTON: &str = "download-button";

const GATE: &str = r#"<html><head><title>Downloading... - -</title></head><body>
<span id="countdown"></span>
<a id="download-button" class="gate-btn disabled" rel="nofollow" href="/getfile.php?id=1000342&amp;token=0123456789abcdef&amp;filename=Sample%20Release%20580">wait</a>
<script>(function(){var s=5,b=document.getElementById("download-button");})();</script>
</body></html>"#;

#[test]
fn finds_the_button_link_and_wait() {
    assert_eq!(
        parse_download_gate(GATE, BUTTON),
        Some(DownloadGate {
            path: "getfile.php?id=1000342&token=0123456789abcdef&filename=Sample%20Release%20580"
                .into(),
            wait_secs: 5,
        })
    );
}

#[test]
fn the_button_id_comes_from_settings() {
    assert_eq!(parse_download_gate(GATE, "other-button"), None);
    let renamed = GATE.replace("download-button", "go");
    assert!(parse_download_gate(&renamed, "go").is_some());
}

#[test]
fn other_pages_are_not_a_gate() {
    assert_eq!(
        parse_download_gate("<html><body>nothing</body></html>", BUTTON),
        None
    );
}

#[test]
fn wait_defaults_to_five_and_is_capped() {
    let no_count = GATE.replace("var s=5,", "");
    assert_eq!(parse_download_gate(&no_count, BUTTON).unwrap().wait_secs, 5);
    let long = GATE.replace("var s=5,", "var s=900,");
    assert_eq!(parse_download_gate(&long, BUTTON).unwrap().wait_secs, 30);
}
