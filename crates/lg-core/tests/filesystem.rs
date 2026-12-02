//! Filesystem capability probe tests.
//!
//! The classification tables are pure functions, so every platform checks
//! every table. The live probe is checked where it has an implementation.

use lg_core::durability::{
    classify_fs_name, classify_linux_magic, probe_filesystem, FilesystemClass, FilesystemProbe,
};
use lg_core::engine::{filesystem_refusal, init, InitOptions};

#[test]
fn linux_magic_numbers_are_classified() {
    use FilesystemClass::{Fat, Local, Network, Unknown};
    let cases = [
        (0xEF53, "ext4", Local),
        (0x5846_5342, "xfs", Local),
        (0x9123_683E, "btrfs", Local),
        (0xF2F5_2010, "f2fs", Local),
        (0x0102_1994, "tmpfs", Local),
        (0x794C_7630, "overlayfs", Local),
        (0x6969, "nfs", Network),
        (0x517B, "smb", Network),
        (0xFF53_4D42, "cifs", Network),
        (0xFE53_4D42, "smb2", Network),
        (0x00C3_6400, "ceph", Network),
        (0x4D44, "vfat", Fat),
        (0x2011_BAB0, "exfat", Fat),
        (0x6573_5546, "fuse", Unknown),
        (0x0102_1997, "9p", Unknown),
        (0x5DCA_2DF5, "sdcardfs", Unknown),
        (0x1234_5678, "unknown", Unknown),
    ];
    for (magic, name, class) in cases {
        assert_eq!(
            classify_linux_magic(magic),
            (name, class),
            "magic {magic:#x}"
        );
    }
}

#[test]
fn platform_type_names_are_classified() {
    use FilesystemClass::{Fat, Local, Network, Unknown};
    let cases = [
        ("NTFS", Local),
        ("ReFS", Local),
        ("apfs", Local),
        ("hfs", Local),
        ("FAT32", Fat),
        ("FAT", Fat),
        ("exFAT", Fat),
        ("msdos", Fat),
        ("smbfs", Network),
        ("nfs", Network),
        ("webdav", Network),
        ("afpfs", Network),
        ("osxfuse", Unknown),
        ("macfuse", Unknown),
        ("", Unknown),
    ];
    for (name, class) in cases {
        assert_eq!(classify_fs_name(name), class, "{name:?}");
    }
}

#[test]
fn init_refuses_network_always_and_fat_unless_accepted() {
    let strict = InitOptions::default();
    let accepting = InitOptions {
        allow_unsafe_filesystem: true,
    };
    assert!(filesystem_refusal(FilesystemClass::Network, strict).is_some());
    assert!(
        filesystem_refusal(FilesystemClass::Network, accepting).is_some(),
        "the escape hatch is for FAT only; a network mount is never accepted"
    );
    assert!(filesystem_refusal(FilesystemClass::Fat, strict).is_some());
    assert!(filesystem_refusal(FilesystemClass::Fat, accepting).is_none());
    for options in [strict, accepting] {
        assert!(filesystem_refusal(FilesystemClass::Local, options).is_none());
        assert!(
            filesystem_refusal(FilesystemClass::Unknown, options).is_none(),
            "an unrecognised filesystem is reported, never refused"
        );
    }
}

#[test]
fn only_a_local_filesystem_has_no_warnings() {
    let probe = |class| FilesystemProbe {
        fs_type: "examplefs".to_string(),
        class,
    };
    assert!(probe(FilesystemClass::Local).warnings().is_empty());
    for class in [
        FilesystemClass::Network,
        FilesystemClass::Fat,
        FilesystemClass::Unknown,
    ] {
        let warnings = probe(class).warnings();
        assert_eq!(warnings.len(), 1, "{class:?}");
        assert!(warnings[0].contains("examplefs"), "{warnings:?}");
    }
}

#[test]
fn a_missing_path_is_probed_at_its_nearest_existing_ancestor() {
    let tmp = tempfile::tempdir().unwrap();
    let here = probe_filesystem(tmp.path());
    let below = probe_filesystem(&tmp.path().join("not").join("yet").join("created"));
    assert_eq!(here, below);
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[test]
fn the_temp_directory_is_a_local_filesystem_and_init_accepts_it() {
    let tmp = tempfile::tempdir().unwrap();
    let probe = probe_filesystem(tmp.path());
    assert_eq!(probe.class, FilesystemClass::Local, "{probe:?}");
    assert_ne!(probe.fs_type, "unknown");
    init(&tmp.path().join("data")).unwrap();
}
