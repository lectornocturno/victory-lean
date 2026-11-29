//! The title-capture bench's host-side tools (milestone 4): `victory
//! tcompare` and `victory tbench` are thin front ends over this crate, which
//! builds and tests on the host (the app itself only builds for Windows).

pub mod bench;
pub mod compare;
pub mod play;
pub mod png;

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::bench::{self, Outcome};
    use crate::compare::{self, compare_dirs};
    use crate::play::{self, Checksum, Present};
    use crate::png::Rgb;

    const W: u32 = 64;
    const H: u32 = 48;

    fn scene(seed: u32) -> Rgb {
        let mut img = Rgb::filled(W, H, [0, 0, 0]);
        for y in 0..H {
            for x in 0..W {
                let v = [(x * 4) as u8, (y * 5) as u8, ((x + y + seed) * 2) as u8 | 0x40];
                img.pixel_mut(x, y).copy_from_slice(&v);
            }
        }
        img
    }

    /// `img` with +-1 on about a quarter of the samples (temporal noise).
    fn noisy(img: &Rgb, seed: u32) -> Rgb {
        let mut out = img.clone();
        let mut s = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
        for v in &mut out.data {
            s = s.wrapping_mul(1_103_515_245).wrapping_add(12345);
            match (s >> 16) % 8 {
                0 => *v = v.saturating_add(1),
                1 => *v = v.saturating_sub(1),
                _ => {}
            }
        }
        out
    }

    fn hash(img: &Rgb) -> String {
        // Any stable digest will do for the tests.
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for &b in &img.data {
            h = (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
        }
        format!("{h:016x}")
    }

    fn checksums(changed: Option<(u32, &str)>) -> Vec<Checksum> {
        let mut list = Vec::new();
        for n in 1..=2 {
            for (sub, res) in [("1", "7"), ("1", "9"), ("4", "7")] {
                let mut hash = format!("{n}{sub}{res}");
                if changed == Some((n, sub)) && res == "9" {
                    hash += "x";
                }
                list.push(Checksum { n, submission: sub.into(), resource: res.into(), hash });
            }
        }
        list
    }

    fn write_play(dir: &Path, images: &[Rgb], sums: Option<&[Checksum]>) {
        let rows: Vec<(Present, Option<&Rgb>)> = images
            .iter()
            .enumerate()
            .map(|(i, img)| {
                let p = Present {
                    n: i as u32 + 1,
                    frame: (i + 10).to_string(),
                    w: img.w,
                    h: img.h,
                    format: "rgba8".into(),
                    hash: hash(img),
                };
                (p, Some(img))
            })
            .collect();
        play::write(dir, "fnv64", &rows, sums).unwrap();
    }

    fn clean() -> Vec<Rgb> {
        vec![scene(0), scene(1), scene(2)]
    }

    #[test]
    fn equal_plays_pass() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        let sums = checksums(None);
        write_play(&a, &clean(), Some(&sums));
        write_play(&b, &clean(), Some(&sums));
        let cmp = compare_dirs(&a, &b).unwrap();
        assert!(cmp.pass(f64::INFINITY));
        assert_eq!(cmp.min_psnr(), Some(f64::INFINITY));
        assert!(cmp.presents.iter().all(|p| p.hash_equal == Some(true) && p.max_diff == 0));
        assert!(cmp.first_present_difference().is_none());
        assert!(cmp.first_checksum_difference().is_none());
        // Two equal plays: the floor is exact.
        assert_eq!(compare::own_floor(&a, &b).unwrap().1, f64::INFINITY);
    }

    #[test]
    fn noise_above_the_floor_passes() {
        let t = tempfile::tempdir().unwrap();
        let dirs: Vec<_> = ["c", "d", "e"].iter().map(|n| t.path().join(n)).collect();
        for (k, dir) in dirs.iter().enumerate() {
            let images: Vec<Rgb> = clean().iter().enumerate().map(|(i, img)| noisy(img, (k * 10 + i) as u32)).collect();
            write_play(dir, &images, None);
        }
        let (min, floor) = compare::own_floor(&dirs[0], &dirs[1]).unwrap();
        assert!(min.is_finite() && min > 45.0, "min {min}");
        assert_eq!(floor, min - compare::FLOOR_MARGIN_DB);
        let cmp = compare_dirs(&dirs[2], &dirs[0]).unwrap();
        assert!(cmp.presents.iter().all(|p| p.hash_equal == Some(false)));
        assert!(!cmp.pass(f64::INFINITY), "noise is not exact");
        assert!(cmp.pass(floor), "{}", cmp.report(floor));

        compare::write_floor(t.path(), floor, "test").unwrap();
        let back = compare::read_floor(t.path()).unwrap().unwrap();
        assert!((back - floor).abs() < 0.01);
        compare::write_floor(t.path(), f64::INFINITY, "exact").unwrap();
        assert_eq!(compare::read_floor(t.path()).unwrap(), Some(f64::INFINITY));
    }

    #[test]
    fn broken_pictures_are_caught_and_named() {
        let t = tempfile::tempdir().unwrap();
        let reference = t.path().join("ref");
        write_play(&reference, &clean(), None);
        // A floor a noisy play would set.
        let floor = 40.0;

        // A channel zeroed from present 1 on.
        let zeroed: Vec<Rgb> = clean()
            .into_iter()
            .map(|mut img| {
                img.data.chunks_exact_mut(3).for_each(|p| p[1] = 0);
                img
            })
            .collect();
        let a = t.path().join("zeroed");
        write_play(&a, &zeroed, None);
        let cmp = compare_dirs(&a, &reference).unwrap();
        assert!(!cmp.pass(floor));
        assert_eq!(cmp.first_present_failure(floor).unwrap().n, 1);
        assert!(cmp.min_psnr().unwrap() < 20.0);

        // A black region (2% of the picture) in present 2 only.
        let mut images = clean();
        for y in 10..13 {
            for x in 20..40 {
                images[1].pixel_mut(x, y).copy_from_slice(&[0, 0, 0]);
            }
        }
        let b = t.path().join("black");
        write_play(&b, &images, None);
        let cmp = compare_dirs(&b, &reference).unwrap();
        assert!(!cmp.pass(floor));
        let first = cmp.first_present_failure(floor).unwrap();
        assert_eq!((first.n, first.first_pixel), (2, Some((20, 10))));
        assert!((first.differing - 60.0 * 100.0 / (W * H) as f64).abs() < 1e-9);
        assert!(cmp.present_detail(floor).contains("first difference: present 2"));
        assert!(cmp.report(floor).contains("result: FAIL"));

        // A missing present and a size change are failures too.
        let c = t.path().join("short");
        write_play(&c, &clean()[..2], None);
        let cmp = compare_dirs(&c, &reference).unwrap();
        assert_eq!(cmp.first_present_failure(0.0).unwrap().n, 3);
        let mut images = clean();
        images[0] = Rgb::filled(W / 2, H, [1, 2, 3]);
        let d = t.path().join("size");
        write_play(&d, &images, None);
        let cmp = compare_dirs(&d, &reference).unwrap();
        assert!(cmp.first_present_failure(0.0).unwrap().problem.as_ref().unwrap().contains("size"));
    }

    #[test]
    fn checksum_difference_is_named() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        write_play(&a, &clean(), Some(&checksums(None)));
        write_play(&b, &clean(), Some(&checksums(Some((2, "1")))));
        let cmp = compare_dirs(&a, &b).unwrap();
        assert!(cmp.presents_pass(f64::INFINITY));
        assert!(!cmp.pass(f64::INFINITY));
        let c = cmp.first_checksum_difference().unwrap();
        assert_eq!((c.n, c.submission.as_str(), c.resource.as_str()), (2, "1", "9"));
        assert!(cmp.checksum_detail().contains("present 2 submission 1 resource 9"));
    }

    #[test]
    fn known_failure_is_known_and_others_fail() {
        let t = tempfile::tempdir().unwrap();
        let capture = t.path().join("cap-a");
        write_play(&capture.join("reference"), &clean(), None);
        compare::write_floor(&capture, 40.0, "test").unwrap();
        let out = t.path().join("out");
        let mut images = clean();
        images[2].data.iter_mut().for_each(|v| *v = 0);
        write_play(&out, &images, None);
        let asked = bench::Asked { frames: bench::Frames::parse("all").unwrap(), min_presents: None };

        let none = bench::check_capture(&capture, &out, (true, "exit 0".into()), &asked, None, &[], None).unwrap();
        let by = |rows: &[bench::CheckResult], c: &str| rows.iter().find(|r| r.check == c).unwrap().outcome.clone();
        assert_eq!(by(&none, "play"), Outcome::Pass);
        assert_eq!(by(&none, "reference.presents"), Outcome::Fail);
        assert_eq!(by(&none, "reference.checksums"), Outcome::Skip);
        assert_eq!(by(&none, "last.presents"), Outcome::Skip);

        let known = bench::parse_known(
            "[[known]]\ncapture = \"cap-a\"\ncheck = \"reference.presents\"\nreason = \"history effect\"\n",
        )
        .unwrap();
        let rows = bench::check_capture(&capture, &out, (true, "exit 0".into()), &asked, None, &known, None).unwrap();
        assert_eq!(by(&rows, "reference.presents"), Outcome::Known("history effect".into()));
        let b = bench::Bench { results: rows };
        assert_eq!(b.unknown_failures(), 0);
        assert!(b.tsv().contains("cap-a\treference.presents\tknown\t"));

        // The same entry does not cover a failing play.
        let rows = bench::check_capture(&capture, &out, (false, "exit 3".into()), &asked, None, &known, None).unwrap();
        assert_eq!(by(&rows, "play"), Outcome::Fail);
        assert_eq!(bench::Bench { results: rows }.unknown_failures(), 1);
    }

    /// The reference is checked with the sanity threshold over the presents
    /// the play produced; the last good run with the floor (exact here).
    #[test]
    fn reference_uses_the_threshold_and_last_the_floor() {
        let t = tempfile::tempdir().unwrap();
        let capture = t.path().join("cap-r");
        write_play(&capture.join("reference"), &clean(), None);
        // A play of the first present only, off by noise (well above 30 dB).
        let out = t.path().join("out");
        write_play(&out, &[noisy(&clean()[0], 7)], None);
        let last = t.path().join("last");
        write_play(&last.join("cap-r"), &clean()[..1], None);
        let asked = bench::Asked::default();
        let by = |rows: &[bench::CheckResult], c: &str| rows.iter().find(|r| r.check == c).unwrap().clone();

        let rows = bench::check_capture(&capture, &out, (true, "exit 0".into()), &asked, Some(&last), &[], None).unwrap();
        let reference = by(&rows, "reference.presents");
        assert_eq!(reference.outcome, Outcome::Pass, "{}", reference.detail);
        assert!(reference.detail.contains("threshold 30.00 dB, 2 reference present(s) after frames 1..1 not compared"), "{}", reference.detail);
        // No floor.txt: the last run must be exact, and noise is not.
        let last_row = by(&rows, "last.presents");
        assert_eq!(last_row.outcome, Outcome::Fail);
        assert!(last_row.detail.starts_with("floor exact"), "{}", last_row.detail);

        // A threshold above the noise fails the reference: per capture, then
        // overridden for the run.
        std::fs::write(compare::reference_db_file(&capture), "# test\n90\n").unwrap();
        let rows = bench::check_capture(&capture, &out, (true, "exit 0".into()), &asked, Some(&last), &[], None).unwrap();
        assert_eq!(by(&rows, "reference.presents").outcome, Outcome::Fail);
        let rows = bench::check_capture(&capture, &out, (true, "exit 0".into()), &asked, Some(&last), &[], Some(30.0)).unwrap();
        assert_eq!(by(&rows, "reference.presents").outcome, Outcome::Pass);

        // A play with no presents fails the reference, and the play check.
        let empty = t.path().join("empty");
        write_play(&empty, &[], None);
        let rows = bench::check_capture(&capture, &empty, (true, "exit 0".into()), &asked, None, &[], None).unwrap();
        assert_eq!(by(&rows, "reference.presents").outcome, Outcome::Fail);
        assert_eq!(by(&rows, "play").outcome, Outcome::Fail);
    }

    #[test]
    fn frames_are_read_as_the_player_reads_them() {
        let last = |t: &str| bench::Frames::parse(t).unwrap().last();
        assert_eq!((last("all"), last("1..1"), last("2..3"), last("2")), (None, Some(1), Some(3), Some(2)));
        assert_eq!(bench::Frames::default(), bench::Frames::parse("1..1").unwrap());
        for bad in ["", "0..1", "3..2", "1..", "some"] {
            assert!(bench::Frames::parse(bad).is_err(), "{bad}");
        }
        let asked = |t: &str, min| bench::Asked { frames: bench::Frames::parse(t).unwrap(), min_presents: min };
        // (reference presents) -> presents needed.
        assert_eq!((asked("all", None).need(3), asked("all", None).need(0)), (3, 1));
        assert_eq!((asked("1..2", None).need(3), asked("1..5", None).need(3), asked("1..2", None).need(0)), (2, 3, 2));
        assert_eq!(asked("all", Some(1)).need(3), 1);
    }

    /// A play that stops short of the frames asked for fails `play` and
    /// `reference.presents`, however good the presents it did produce.
    #[test]
    fn a_play_short_of_the_frames_asked_fails() {
        let t = tempfile::tempdir().unwrap();
        let capture = t.path().join("cap-s");
        write_play(&capture.join("reference"), &clean(), None);
        // Present 1 only, equal to the reference's.
        let out = t.path().join("out");
        write_play(&out, &clean()[..1], None);
        let by = |rows: &[bench::CheckResult], c: &str| rows.iter().find(|r| r.check == c).unwrap().clone();
        let check = |frames: &str, min_presents| {
            let asked = bench::Asked { frames: bench::Frames::parse(frames).unwrap(), min_presents };
            let rows = bench::check_capture(&capture, &out, (true, "exit 0".into()), &asked, None, &[], None).unwrap();
            (by(&rows, "play"), by(&rows, "reference.presents"))
        };

        // Asked for frame 1: both pass, the rest of the reference is noted.
        let (play, reference) = check("1..1", None);
        assert_eq!((play.outcome, reference.outcome), (Outcome::Pass, Outcome::Pass));
        assert!(play.detail.contains("1 present(s), 1 needed"), "{}", play.detail);
        assert!(reference.detail.contains("2 reference present(s) after frames 1..1 not compared"), "{}", reference.detail);

        // Asked for all three, or for two: both fail, the missing present named.
        for (frames, need) in [("all", 3), ("1..2", 2), ("2..2", 2)] {
            let (play, reference) = check(frames, None);
            assert_eq!((play.outcome, reference.outcome), (Outcome::Fail, Outcome::Fail), "{frames}");
            assert!(play.detail.contains(&format!("1 present(s), {need} needed (frames {frames}): too few")), "{}", play.detail);
            assert!(reference.detail.contains("first difference: present 2 (missing in a)"), "{}", reference.detail);
        }

        // --min-presents moves the play check only: the reference presents
        // within the frames asked for must still all be played.
        let (play, reference) = check("all", Some(1));
        assert_eq!((play.outcome, reference.outcome), (Outcome::Pass, Outcome::Fail));
        let (play, reference) = check("1..1", Some(2));
        assert_eq!((play.outcome, reference.outcome), (Outcome::Fail, Outcome::Pass));

        // The whole window played: all pass.
        write_play(&out, &clean(), None);
        let (play, reference) = check("all", None);
        assert_eq!((play.outcome, reference.outcome), (Outcome::Pass, Outcome::Pass), "{}", reference.detail);
        assert!(!reference.detail.contains("not compared"), "{}", reference.detail);
    }

    #[test]
    fn the_repository_list_parses() {
        let list = bench::parse_known(include_str!("../../../bench/known-failures.toml")).unwrap();
        assert!(list.is_empty());
    }

    /// The whole runner with a stand-in player (a shell script copying a
    /// prepared folder), then compared with the reference and a last run.
    #[cfg(unix)]
    #[test]
    fn runner_end_to_end() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let good = t.path().join("cap-good");
        let bad = t.path().join("cap-bad");
        for cap in [&good, &bad] {
            write_play(&cap.join("reference"), &clean(), None);
            // What the stand-in player "plays".
            let mut images = clean();
            if cap == &bad {
                images[0].data.chunks_exact_mut(3).for_each(|p| p[0] = 0);
            }
            write_play(&cap.join("canned"), &images, None);
        }
        let player = t.path().join("player.sh");
        // (Refuses to play unless it is given the frames asked for.)
        std::fs::write(&player, "#!/bin/sh\n[ \"$3\" = all ] || exit 9\ncp \"$1\"/canned/* \"$2\"/\n").unwrap();
        std::fs::set_permissions(&player, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut options = bench::Options {
            captures: vec![good.clone(), bad.clone()],
            player: vec![player.to_string_lossy().into(), "{capture}".into(), "{out}".into(), "{frames}".into()],
            known: vec![],
            last: None,
            out: t.path().join("run1"),
            asked: bench::Asked { frames: bench::Frames::parse("all").unwrap(), min_presents: None },
            attempts: 3,
            reference_db: None,
        };
        let first = bench::run(&options).unwrap();
        assert_eq!(first.unknown_failures(), 1, "{}", first.report());
        let tsv = std::fs::read_to_string(options.out.join("bench-result.tsv")).unwrap();
        assert!(tsv.contains("cap-bad\treference.presents\tfail\t"));
        assert!(tsv.contains("cap-good\treference.presents\tpass\t"));

        // Second run against the first as the last good run, the bad
        // capture listed as known.
        options.last = Some(options.out.clone());
        options.out = t.path().join("run2");
        options.known = bench::parse_known(
            "[[known]]\ncapture = \"cap-bad\"\ncheck = \"reference.presents\"\nreason = \"expected\"\n",
        )
        .unwrap();
        let second = bench::run(&options).unwrap();
        assert_eq!(second.unknown_failures(), 0, "{}", second.report());
        let last = second.results.iter().filter(|r| r.check == "last.presents");
        assert!(last.clone().count() == 2 && last.into_iter().all(|r| r.outcome == Outcome::Pass));
        assert!(second.report().contains("known reference.presents: expected"));
    }

    #[cfg(unix)]
    #[test]
    fn a_card_loss_is_retried_and_counted_apart() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let t = dir.path().to_owned();
        let cap = t.join("cap-loss");
        let img = Rgb::filled(8, 4, [10, 20, 30]);
        write_play(&cap.join("reference"), &[img.clone()], None);
        write_play(&cap.join("canned"), &[img], None);
        // Loses the card on the first attempt, plays on the second.
        let player = t.join("player.sh");
        std::fs::write(
            &player,
            "#!/bin/sh\nif [ ! -f \"$1/tried\" ]; then touch \"$1/tried\"; echo 'DEVICE_LOST'; exit 1; fi\ncp \"$1\"/canned/* \"$2\"/\n",
        )
        .unwrap();
        std::fs::set_permissions(&player, std::fs::Permissions::from_mode(0o755)).unwrap();
        let options = bench::Options {
            captures: vec![cap.clone()],
            player: vec![player.to_string_lossy().into(), "{capture}".into(), "{out}".into()],
            known: vec![],
            last: None,
            out: t.join("run"),
            asked: bench::Asked { frames: bench::Frames::parse("all").unwrap(), min_presents: None },
            attempts: 3,
            reference_db: None,
        };
        let b = bench::run(&options).unwrap();
        assert_eq!(b.unknown_failures(), 0, "{}", b.report());
        assert!(b.results.iter().any(|r| r.check == "play.attempt-1" && r.outcome == Outcome::Loss));
        assert!(b.report().contains("old-core card losses: 1"));
    }
}
