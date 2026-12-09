// Executable specification, reachable only in app_tx::tests. It performs no service actions,
// makes no assertion about release compatibility, and has no SQLite or launchd capability.
// A production authority for monotonic admission and authenticated compatibility is NOT supplied.
mod auto_bridge_model {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Owner {
        generation: String,
        exe: String,
        plist: String,
    }
    #[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Binding {
        job: String,
        install: (PathBuf, u64, u64),
        store: (PathBuf, u64, u64),
        source: Owner,
        target: Owner,
    }
    #[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
    enum Phase {
        Staged,
        Chosen,
        Admitted,
        Aborted,
    }
    #[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Record {
        binding: Binding,
        phase: Phase,
    }
    // Effects describe layout only. Neither ACK state nor any DB checkpoint/backup/restore,
    // service API, old generation executable, or path to a DB write is an effect.
    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    enum Plan {
        KeepSource,
        RepairSourceLayout,
        RepairTargetLayout,
        HealthOnly,
        VerifyRunningTarget,
    }
    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    enum Refusal {
        NoVerifiedPair,
        UntrustedHistory,
        UnexpectedOwner,
    }

    // The ref model's independently retained exact head represents the *required* provenance
    // and rollback protection, not an implementable proof from a marker in the user directory.
    // No fallback from a missing head, missing pair or altered bytes. It is deliberately
    // impossible to manufacture an authority from the actual update job, plist or journal.
    fn checked<'a>(
        pair: Option<&Binding>,
        head: Option<&'a Record>,
        file: &[u8],
    ) -> Result<&'a Record, Refusal> {
        let pair = pair.ok_or(Refusal::NoVerifiedPair)?;
        let head = head.ok_or(Refusal::UntrustedHistory)?;
        let seen: Record = serde_json::from_slice(file).map_err(|_| Refusal::UntrustedHistory)?;
        if seen != *head
            || &head.binding != pair
            || pair.source.generation == pair.target.generation
            || pair.source.exe == pair.target.exe
            || pair.source.plist == pair.target.plist
        {
            return Err(Refusal::UntrustedHistory);
        }
        Ok(head)
    }
    fn plan(record: &Record, observed: &Owner) -> Result<Plan, Refusal> {
        let b = &record.binding;
        let old_image = observed.generation == b.source.generation && observed.exe == b.source.exe;
        let new_image = observed.generation == b.target.generation && observed.exe == b.target.exe;
        let old_plist = observed.plist == b.source.plist;
        let new_plist = observed.plist == b.target.plist;
        if !(old_image || new_image) || !(old_plist || new_plist) {
            return Err(Refusal::UnexpectedOwner);
        }
        Ok(match record.phase {
            Phase::Staged | Phase::Aborted if old_image && old_plist => Plan::KeepSource,
            Phase::Staged | Phase::Aborted => Plan::RepairSourceLayout,
            Phase::Chosen | Phase::Admitted if !new_image || !new_plist => Plan::RepairTargetLayout,
            Phase::Chosen => Plan::HealthOnly,
            Phase::Admitted => Plan::VerifyRunningTarget,
        })
    }
    // A disk plist does NOT say what launchd cached or which executable is running.
    // The caller must have observed the registered job, its actual executable generation
    // and the launch descriptor used by that instance. This fixture supplies observations;
    // an actual macOS attestor and an application-side admission gate are still missing.
    fn can_serve(record: &Record, disk: &Owner, running: Option<&Owner>) -> bool {
        plan(record, disk) == Ok(Plan::VerifyRunningTarget)
            && running == Some(&record.binding.target)
    }
    fn advance(record: &Record, observed: &Owner, next: Phase) -> Result<Record, Refusal> {
        let current = plan(record, observed)?;
        match (record.phase, current, next) {
            (Phase::Staged, Plan::KeepSource, Phase::Chosen | Phase::Aborted)
            | (Phase::Chosen, Plan::HealthOnly, Phase::Admitted) => Ok(Record {
                binding: record.binding.clone(),
                phase: next,
            }),
            _ => Err(Refusal::UntrustedHistory),
        }
    }
    fn identity(p: &Path) -> (PathBuf, u64, u64) {
        let p = fs::canonicalize(p).unwrap();
        let m = fs::metadata(&p).unwrap();
        (p, m.dev(), m.ino())
    }
    // Test-only fixture. The receipt is a claim for this pair, NOT a certification that
    // v1.4.1 and 1.5 understand all old/new records, permissions, TCC or user CLI behavior.
    fn fixture(s: &CrashedUpdateSeed, old_plist: &[u8]) -> Binding {
        let p = &s.env.paths;
        let owner = |generation: &str, plist: &[u8]| Owner {
            generation: generation.into(),
            exe: file_sha256(&p.generation_app_executable(generation)).unwrap(),
            plist: sha256_bytes(plist),
        };
        Binding {
            job: s.tx_id.clone(),
            install: identity(&p.config_dir),
            store: identity(&p.config_dir.join("state.db")),
            source: owner(&s.env.gen_a, old_plist),
            target: owner(&s.gen_b, &target_plist(s, old_plist)),
        }
    }
    fn target_plist(s: &CrashedUpdateSeed, source: &[u8]) -> Vec<u8> {
        // Uses only the generation-key rewrite, *not* the single-host/App installer.
        let target = update_host_plist(source, &s.gen_b).unwrap();
        let desc = describe_service(Some(&target), &s.env.paths).unwrap();
        assert_eq!(desc.layout, Some(ServiceLayout::SplitCandidateV1));
        assert_eq!(desc.env["HERDR_MCP_TCC_BROKER"], "1");
        let reverse = update_host_plist(&target, &s.env.gen_a).unwrap();
        assert_eq!(source, reverse); // all args, broker environment and unrelated fields preserved
        target
    }
    fn observed_owner(s: &CrashedUpdateSeed) -> Owner {
        let p = &s.env.paths;
        let target_path = current_target(p).unwrap().unwrap();
        let name = target_path.file_name().unwrap().to_str().unwrap();
        assert_eq!(target_path, PathBuf::from("generations").join(name));
        let exe = fs::canonicalize(&p.current_binary).unwrap();
        assert_eq!(
            exe,
            fs::canonicalize(p.generation_app_executable(name)).unwrap()
        );
        Owner {
            generation: name.into(),
            exe: file_sha256(&exe).unwrap(),
            plist: sha256_bytes(&fs::read(&p.plist).unwrap()),
        }
    }
    fn persist(file: &Path, r: &Record) {
        atomic_write_fsynced(file, &serde_json::to_vec(r).unwrap(), 0o600).unwrap()
    }

    #[test]
    fn auto_bridge_reentry_reconciles_mixed_legacy_owner_at_each_phase_without_db_actions() {
        let s = seed_crashed_update(
            "auto-bridge-mixed",
            AppBundleRenameStage::Bootstrapped,
            false,
        );
        let p = &s.env.paths;
        let (_listener, _, legacy) = write_mixed_legacy_plist(p, &s.env.gen_a, true);
        let pair = fixture(&s, &legacy);
        assert_eq!(
            describe_service(Some(&legacy), p).unwrap().layout,
            Some(ServiceLayout::SplitCandidateV1)
        );
        let mixed = observed_owner(&s);
        assert_eq!(mixed.generation, pair.target.generation);
        assert_eq!(mixed.exe, pair.target.exe);
        assert_eq!(mixed.plist, pair.source.plist);
        let ledger = snapshot_ledger_bytes(&p.config_dir);
        let file = s.env.root.join("install-intent.json");
        let staged = Record {
            binding: pair.clone(),
            phase: Phase::Staged,
        };
        let aborted = advance(&staged, &pair.source, Phase::Aborted).unwrap();
        let chosen = advance(&staged, &pair.source, Phase::Chosen).unwrap();
        let admitted = advance(&chosen, &pair.target, Phase::Admitted).unwrap();
        assert!(advance(&staged, &mixed, Phase::Chosen).is_err());
        assert!(advance(&chosen, &mixed, Phase::Admitted).is_err());
        assert!(advance(&admitted, &pair.target, Phase::Aborted).is_err());
        for (head, mixed_plan, old_plan, target_plan) in [
            (
                &staged,
                Plan::RepairSourceLayout,
                Plan::KeepSource,
                Plan::RepairSourceLayout,
            ),
            (
                &aborted,
                Plan::RepairSourceLayout,
                Plan::KeepSource,
                Plan::RepairSourceLayout,
            ),
            (
                &chosen,
                Plan::RepairTargetLayout,
                Plan::RepairTargetLayout,
                Plan::HealthOnly,
            ),
            (
                &admitted,
                Plan::RepairTargetLayout,
                Plan::RepairTargetLayout,
                Plan::VerifyRunningTarget,
            ),
        ] {
            persist(&file, head);
            // Cold read after a durable phase write, with no in-memory operation context.
            let bytes = fs::read(&file).unwrap();
            let r = checked(Some(&pair), Some(head), &bytes).unwrap();
            for (o, want) in [
                (&mixed, mixed_plan),
                (&pair.source, old_plan),
                (&pair.target, target_plan),
            ] {
                assert_eq!(plan(r, o), Ok(want));
            }
        }
        assert!(snapshot_ledger_bytes(&p.config_dir) == ledger);
        assert_eq!(observed_owner(&s), mixed);
    }

    #[test]
    fn auto_bridge_real_disk_crash_prefixes_in_both_orders_do_not_imply_launchd_reloaded() {
        let s = seed_crashed_update(
            "auto-bridge-orders",
            AppBundleRenameStage::Bootstrapped,
            false,
        );
        let p = &s.env.paths;
        let (_listener, _, source) = write_mixed_legacy_plist(p, &s.env.gen_a, true);
        let target = target_plist(&s, &source);
        let pair = fixture(&s, &source);
        let file = s.env.root.join("install-intent.json");
        let ledger = snapshot_ledger_bytes(&p.config_dir);
        let stale_cached = Owner {
            plist: pair.source.plist.clone(),
            ..pair.target.clone()
        };
        for phase in [
            Phase::Staged,
            Phase::Chosen,
            Phase::Admitted,
            Phase::Aborted,
        ] {
            let head = Record {
                binding: pair.clone(),
                phase,
            };
            persist(&file, &head);
            for pointer_first in [true, false] {
                switch_current_generation_id(p, &s.env.gen_a).unwrap();
                atomic_write_fsynced(&p.plist, &source, 0o600).unwrap();
                for prefix in 0..=2 {
                    if prefix > 0 {
                        if (prefix == 1) == pointer_first {
                            switch_current_generation_id(p, &s.gen_b).unwrap();
                        } else {
                            atomic_write_fsynced(&p.plist, &target, 0o600).unwrap();
                        }
                    }
                    let bytes = fs::read(&file).unwrap();
                    let cold = checked(Some(&pair), Some(&head), &bytes).unwrap();
                    let disk = observed_owner(&s);
                    let want = match (phase, prefix) {
                        (Phase::Staged | Phase::Aborted, 0) => Plan::KeepSource,
                        (Phase::Staged | Phase::Aborted, _) => Plan::RepairSourceLayout,
                        (Phase::Chosen, 2) => Plan::HealthOnly,
                        (Phase::Admitted, 2) => Plan::VerifyRunningTarget,
                        _ => Plan::RepairTargetLayout,
                    };
                    assert_eq!(
                        plan(cold, &disk),
                        Ok(want),
                        "{phase:?} pointer_first={pointer_first} prefix={prefix}"
                    );
                    for cached in [
                        None,
                        Some(&pair.source),
                        Some(&stale_cached),
                        Some(&pair.target),
                    ] {
                        assert_eq!(
                            can_serve(cold, &disk, cached),
                            phase == Phase::Admitted && prefix == 2 && cached == Some(&pair.target)
                        );
                    }
                }
            }
        }
        assert!(snapshot_ledger_bytes(&p.config_dir) == ledger);
    }

    #[test]
    fn auto_bridge_no_trusted_head_no_verified_pair_and_contradictions_refuse() {
        let s = seed_crashed_update(
            "auto-bridge-reject",
            AppBundleRenameStage::Bootstrapped,
            false,
        );
        let (_listener, _, legacy) = write_mixed_legacy_plist(&s.env.paths, &s.env.gen_a, true);
        let pair = fixture(&s, &legacy);
        let h = Record {
            binding: pair.clone(),
            phase: Phase::Staged,
        };
        let file = s.env.root.join("install-intent.json");
        persist(&file, &h);
        let bytes = fs::read(&file).unwrap();
        let ledger = snapshot_ledger_bytes(&s.env.paths.config_dir);
        assert_eq!(
            checked(None, Some(&h), &bytes),
            Err(Refusal::NoVerifiedPair)
        );
        assert_eq!(
            checked(Some(&pair), None, &bytes),
            Err(Refusal::UntrustedHistory)
        );
        for bad in [b"".as_slice(), b"{}", b"{\"admitted\":true}"] {
            assert_eq!(
                checked(Some(&pair), Some(&h), bad),
                Err(Refusal::UntrustedHistory)
            );
        }
        let mut other = pair.clone();
        other.store.2 += 1;
        assert!(checked(Some(&other), Some(&h), &bytes).is_err());
        other = pair.clone();
        other.install.1 += 1;
        assert!(checked(Some(&other), Some(&h), &bytes).is_err());
        let forged = Record {
            phase: Phase::Admitted,
            ..h.clone()
        };
        assert!(checked(Some(&pair), Some(&h), &serde_json::to_vec(&forged).unwrap()).is_err());
        assert!(checked(Some(&pair), Some(&forged), &bytes).is_err()); // stale pre-commit journal
        let mut o = observed_owner(&s);
        o.generation = pair.source.generation.clone();
        assert_eq!(plan(&h, &o), Err(Refusal::UnexpectedOwner)); // generation/exe disagree
        o = pair.target.clone();
        o.plist = "unknown owner".into();
        assert_eq!(plan(&h, &o), Err(Refusal::UnexpectedOwner));
        assert!(ledger == snapshot_ledger_bytes(&s.env.paths.config_dir));
        assert_eq!(fs::read(&file).unwrap(), bytes);
    }

    #[test]
    fn auto_bridge_concurrent_acked_write_survives_chosen_admitted_and_reentry() {
        // This is a separate real process with a connection opened before the bridge starts;
        // it executes our exact build's writer API, not a released v1.4.1 executable.
        let s = seed_crashed_update(
            "writer-fence-auto-bridge",
            AppBundleRenameStage::Bootstrapped,
            false,
        );
        let p = &s.env.paths;
        let (_listener, _, legacy) = write_mixed_legacy_plist(p, &s.env.gen_a, true);
        let pair = fixture(&s, &legacy);
        let mut writer = FenceProbe::start(p, "owner");
        let before = snapshot_ledger_bytes(&p.config_dir);
        let staged = Record {
            binding: pair.clone(),
            phase: Phase::Staged,
        };
        let chosen = advance(&staged, &pair.source, Phase::Chosen).unwrap();
        let file = s.env.root.join("install-intent.json");
        persist(&file, &staged);
        persist(&file, &chosen);
        assert_eq!(plan(&chosen, &pair.target), Ok(Plan::HealthOnly));
        assert!(before == snapshot_ledger_bytes(&p.config_dir));
        // Business writer is intentionally independent of the layout state machine.
        writer.channel.write_all(b"G").unwrap();
        assert_eq!(fence_recv(&mut writer.channel), b'S');
        assert_eq!(fence_recv(&mut writer.channel), b'A');
        assert!(writer.child.wait().unwrap().success());
        assert_eq!(independently_visible(p, "owner"), 1);
        let after_ack = snapshot_ledger_bytes(&p.config_dir);
        let admitted = advance(&chosen, &pair.target, Phase::Admitted).unwrap();
        persist(&file, &admitted);
        let bytes = fs::read(&file).unwrap();
        let resumed = checked(Some(&pair), Some(&admitted), &bytes).unwrap();
        assert_eq!(
            plan(resumed, &observed_owner(&s)),
            Ok(Plan::RepairTargetLayout)
        );
        assert!(before != after_ack);
        // Apply the only simulated repair we need in this known mixed prefix:
        // current already names B, so fsync only B's legacy-shaped plist.
        atomic_write_fsynced(&p.plist, &target_plist(&s, &legacy), 0o600).unwrap();
        let actual = observed_owner(&s);
        assert_eq!(actual, pair.target);
        assert_eq!(plan(resumed, &actual), Ok(Plan::VerifyRunningTarget));
        assert!(!can_serve(resumed, &actual, None));
        assert!(can_serve(resumed, &actual, Some(&pair.target)));
        assert!(after_ack == snapshot_ledger_bytes(&p.config_dir));
        let mut later = FenceProbe::start(p, "external");
        later.channel.write_all(b"G").unwrap();
        assert_eq!(fence_recv(&mut later.channel), b'S');
        assert_eq!(fence_recv(&mut later.channel), b'A');
        assert!(later.child.wait().unwrap().success());
        assert_eq!(independently_visible(p, "external"), 1);
        let after_both = snapshot_ledger_bytes(&p.config_dir);
        // Old history is not permission for a new reverse operation.
        assert!(advance(resumed, &actual, Phase::Aborted).is_err());
        assert!(after_both == snapshot_ledger_bytes(&p.config_dir));
        assert_eq!(independently_visible(p, "external"), 1);

        assert_eq!(independently_visible(p, "owner"), 1);
    }
}
