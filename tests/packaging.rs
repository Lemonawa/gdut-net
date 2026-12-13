use gdut_net::packaging::pack_into_file;
use gdut_net::payload::unpack;
use std::fs;

#[test]
fn packs_dir_and_extras_into_single_exe() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let payload = dir.join("payload");
    fs::create_dir(&payload).unwrap();
    let mut expected = vec!["gdut-net.exe"];
    for shortcut in gdut_net::shell_shortcuts::SHORTCUTS {
        if !gdut_net::shell_shortcuts::EXTRA_TARGETS.contains(&shortcut.target) {
            fs::write(payload.join(shortcut.target), b"contents").unwrap();
            expected.push(shortcut.target);
        }
    }
    expected.sort();
    let exe = dir.join("gdut-net.exe");
    fs::write(&exe, b"MZ main exe").unwrap();
    let setup = dir.join("setup.exe");
    fs::write(&setup, b"MZ setup bytes").unwrap();
    let out = dir.join("dist.exe");

    assert!(pack_into_file(&setup, &[], &payload, &out).is_err());
    assert!(!out.exists());
    pack_into_file(&setup, std::slice::from_ref(&exe), &payload, &out).unwrap();

    let bytes = fs::read(&out).unwrap();
    assert_eq!(&bytes[..12], b"MZ setup byt");
    let entries = unpack(&bytes).unwrap().expect("payload");
    let names: Vec<_> = entries.iter().map(|e| e.name.clone()).collect();
    assert_eq!(names, expected);
    assert_eq!(
        entries
            .iter()
            .find(|e| e.name == "gdut-net.exe")
            .unwrap()
            .data,
        b"MZ main exe"
    );
}

#[test]
fn missing_payload_dir_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let setup = tmp.path().join("s.exe");
    fs::write(&setup, b"MZ").unwrap();
    let out = tmp.path().join("o.exe");
    assert!(pack_into_file(&setup, &[], &tmp.path().join("nope"), &out).is_err());
}

#[test]
fn setup_requires_the_main_binary_and_every_shortcut_target_before_install() {
    use gdut_net::packaging::{collect_dir, validate_install_payload};
    use gdut_net::payload::Entry;
    let mut entries = collect_dir(std::path::Path::new("packaging/payload")).unwrap();
    assert!(validate_install_payload(&entries).is_err());
    entries.push(Entry {
        name: "gdut-net.exe".into(),
        data: Vec::new(),
    });
    assert!(validate_install_payload(&entries).is_err());
    entries.last_mut().unwrap().data = b"MZ".to_vec();
    validate_install_payload(&entries).unwrap();
    for name in ["GDUT-NET.EXE", "gdut-net-setup.exe", "gdut-net.exe."] {
        entries.push(Entry {
            name: name.into(),
            data: vec![1],
        });
        assert!(validate_install_payload(&entries).is_err());
        entries.pop();
    }
    entries.retain(|e| e.name != "status.bat");
    assert!(validate_install_payload(&entries).is_err());
}
