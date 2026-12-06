#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
case "${1:-develop}" in
  develop)
    time cargo test --locked --test repertoire_similarity
    time cargo test --locked -p tempo-stockfish-analysis --bin tempo-tactic-worker --test contract
    time npm --prefix ui test
    ;;
  typecheck) time cargo check --locked --workspace --tests ;;
  boundary)
    output=$(mktemp)
    trap 'rm -f "$output"' EXIT
    check_boundary() {
      time cargo test --locked --bin tempo "$1" -- --exact > "$output" || { cat "$output"; exit 1; }
      cat "$output"
      if ! grep -Fxq "test $1 ... ok" "$output"; then
        printf 'Expected exact test to pass: %s\n' "$1" >&2
        exit 1
      fi
    }
    check_boundary db::interactive::move_glyphs::tests::settled_address_discloses_evidence_and_answer_never_reads_it
    check_boundary move_glyph_batch::tests::partial_defense_and_engine_change_retry_with_one_coherent_root
    check_boundary move_glyph_batch::tests::sacrifice_requires_the_solution_to_offer_the_captured_piece
    check_boundary move_glyph_batch::tests::schema_73_migrates_and_batch_checkout_replays_with_no_extra_writes
    check_boundary move_glyph_batch::tests::schema_74_adds_glyphs_without_refencing_study_order
    check_boundary move_glyph_batch::tests::schema_75_adds_glyphs_and_preserves_focused_study
    check_boundary preview_tests::authored_pgn_import_normalizes_then_uses_the_existing_study_card
    check_boundary tactic_capture::tests::retained_capture_and_game_backlogs_share_study_acceptance
    check_boundary daily_store::tests::personal_tactics_are_due_without_using_daily_allocations
    check_boundary daily_store::tests::immediate_tactics_preserve_regular_kind_alternation
    check_boundary daily_store::order::tests::immediate_and_ordinary_planning_skip_unrelated_catalog_growth
    check_boundary daily_store::tests::capture_of_a_prepared_ordinary_tactic_releases_only_its_unissued_slot
    check_boundary daily_store::tests::capture_outside_todays_allocation_keeps_its_published_lane_fresh
    check_boundary daily_store::tests::opening_commitment_and_hold_need_no_tactic_intake_facts
    check_boundary daily_store::tests::daily_preparation_requires_canonical_routes_only_for_the_opening_lane
    check_boundary daily_store::tests::retained_opening_order_uses_only_published_route_availability
    check_boundary daily_store::tests::schema_69_game_puzzle_recency_filters_study_and_the_game_backlog
    check_boundary daily_store::tests::schema_68_personal_tactics_are_due_with_zero_new_allowance
    check_boundary queue_store::tests::tactic_source_selection_uses_only_addressed_queue_capabilities
    check_boundary db::interactive::opening_authoring::tests::catalog_restore_has_no_direct_queue_access_and_save_reconciles_exact_work
    check_boundary chess::mates::tests::shortest_distance_and_all_roots_are_proved
    check_boundary game_pipeline::tests::mates_from_real_import_deduplicate_and_issue_every_shortest_branch
    check_boundary game_pipeline::tests::retained_single_answer_stays_pinned_when_its_game_card_becomes_mate_in_two
    check_boundary capture_publication::tests::immediate_mate_blocks_material_without_waiting_for_the_mate_job
    check_boundary capture_publication::tests::missed_queen_capture_issues_one_card_with_both_safe_answers
    check_boundary capture_publication::tests::material_audit_uses_committed_capture_answers_and_does_not_requalify_legacy_scores
    check_boundary capture_publication::answer_recheck::tests::fallback_mate_receipt_withdraws_material_and_governs_later_fork
    check_boundary capture_publication::answer_recheck::tests::fallback_local_mate_leaves_an_already_published_mate_eligible
    check_boundary capture_publication::answer_recheck::tests::schema_71_recheck_preserves_receipts_and_permanent_study_holds
    check_boundary capture_publication::tests::next_work_reads_the_finding_without_catalog_access
    check_boundary capture_publication::tests::saved_longer_mate_outweighs_material_in_both_submission_orders
    check_boundary capture_publication::tests::late_capture_mate_supersedes_a_retained_fork_in_either_order
    check_boundary job_store::tests::mate_maintenance_retry_does_not_compete_for_foreground_admission
    check_boundary jobs::tests::mate_maintenance_leaves_a_ready_window_at_saturated_tactic_allowance
    check_boundary jobs::tests::mate_maintenance_can_advance_while_opening_projection_stays_unavailable
    check_boundary opening_browser::tests::published_path_and_conflict_use_only_addressed_openings
    check_boundary opening_edit::tests::shared_reply_locates_one_current_authored_route
    check_boundary opening_edit::tests::reactivating_an_archived_route_preserves_the_editing_lines_label
    check_boundary explorer_provider::tests::credential_is_private_and_exposes_only_connection_status
    check_boundary explorer_provider::tests::credential_profiles_and_reserved_paths_cannot_alias
    check_boundary explorer_provider::tests::credentials_require_observed_profile_and_active_dataset
    check_boundary preview_tests::explorer_setup_requires_the_registered_database_file
    check_boundary preview_tests::similar_moves_checks_dataset_before_reading_the_repertoire
    check_boundary db::interactive::opening_authoring::tests::browser_save_receipt_does_not_restore_a_retired_line
    check_boundary preview_tests::browser_opening_save_rejects_invalid_input_and_recovers_accepted_receipts
    check_boundary opening_variants::tests::linked_variant_keeps_shared_replies_and_cuts_only_the_replaced_branch
    check_boundary opening_variants::tests::reaches_shared_coverage_by_transposition
    check_boundary coverage::scan::tests::variant_reentry_follows_changed_shared_coverage_without_restoring_discarded_moves
    check_boundary coverage::scan::tests::variant_scan_and_gap_save_require_an_authored_route_witness
    check_boundary opening_variants::tests::queens_gambit_variant_inherits_the_london_englund_reply
    check_boundary variant_authoring::tests::http_variant_saves_are_fenced_and_replay_without_publishing_cards
    time uv run --project tools/python --locked --no-dev python -B tools/test_coverage.py
    time uv run --project tools/python --locked --no-dev python -B tools/test_opening_miss.py
    check_boundary chess::certified_puzzle_endings_do_not_inherit_legacy_mating_alternatives
    check_boundary chess::forks::tests::a_legal_defense_that_draws_the_exchange_blocks_the_payoff
    check_boundary chess::forks::tests::taking_the_last_piece_into_stalemate_is_not_a_payoff
    check_boundary chess::forks::tests::a_mating_capture_keeps_its_actual_material_gain
    check_boundary capture_publication::tests::scored_fork_payoffs_accept_both_reported_captures_and_replay_old_results
    check_boundary capture_publication::tests::tactic_socket_offers_required_study_before_fork_publication_and_replays
    check_boundary capture_publication::tests::tactic_socket_settles_mate_evidence_while_study_is_preparing
    check_boundary capture_publication::tests::tactic_socket_definite_rejection_backs_off_and_next_can_publish
    check_boundary capture_publication::tests::tactic_socket_replays_only_committed_schema_63_fork_tokens_after_cutover
    check_boundary capture_publication::tests::schema_62_preserves_the_issued_fork_and_updates_future_issuance
    check_boundary capture_publication::tests::retained_fork_converted_to_capture_discloses_its_accepted_scores
    check_boundary capture_publication::tests::retained_capture_qualification_and_mate_audit_settle_in_either_order
    check_boundary db::interactive::tactic_feedback::tests::accepted_misses_disclose_only_saved_scores
    check_boundary db::interactive::tactic_feedback::tests::settled_full_line_compares_its_published_root_after_a_later_miss
    check_boundary capture_publication::tests::pictured_forks_publish_only_the_best_root_with_its_payoff
    check_boundary capture_publication::tests::game_fork_gate_prefers_the_safe_capture_played_in_the_game
    check_boundary capture_publication::tests::fork_compares_attacked_pieces_outside_the_two_display_targets
    check_boundary capture_publication::tests::deep_fork_mate_blocks_material_in_either_commit_order
    check_boundary db::tests::schema_67_holds_published_fork_without_changing_its_saved_content
    check_boundary capture_publication::tests::retained_unproved_fork_withdraws_only_future_study_work
    check_boundary capture_publication::tests::unproved_fork_commits_a_verified_game_finding_without_publication
    check_boundary review::tests::issued_branch_finishes_only_at_its_payoff_and_replays
    check_boundary db::interactive::position_notes::tests::game_and_answered_study_share_only_the_addressed_private_note
    check_boundary opening_study_branches::tests::repertoire_branch_proof_through_study_and_receipts
    check_boundary review::tests::evans_gambit_introductions_share_the_saved_prefix_and_continuation
    check_boundary review::tests::schema_74_fences_prepared_order_and_resumes_issued_pass
    check_boundary review::tests::study_recovers_a_pass_that_references_an_already_consumed_retry
    check_boundary review::tests::italian_reviews_and_introduction_share_one_authored_pass
    check_boundary review::tests::same_day_opening_success_keeps_tomorrow_obligation_until_a_later_day
    check_boundary review::tests::schema_70_retained_study_attempt_resumes_without_a_summary_bucket
    check_boundary review::tests::opening_acceptance_survives_an_unavailable_summary_bucket
    check_boundary review::tests::next_consumes_the_published_target_without_reading_mix_inputs
    check_boundary daily_store::opening_pass::tests::planner_prerequisites_are_metered_and_recover_on_the_same_slot
    check_boundary daily_store::tests::held_forecast_socket_leaves_required_preparation_and_http_study_available
    check_boundary daily_store::tests::failed_forecast_capture_consumes_only_the_optional_daily_claim
    check_boundary puzzle_repair::tests::schema_37_upgrade_repair_and_replay_preserve_original_and_destination_history
    check_boundary db::tests::schema_60_opening_due_projection_preserves_addressed_work
    check_boundary review::tests::ready_tactic_next_survives_opening_route_preparation_denial
    check_boundary review::tests::ready_tactic_next_survives_oversized_waiting_opening_prerequisites
    check_boundary review::tests::schema_58_opening_prompt_and_accepted_receipt_survive_grouping_migration
    check_boundary review::tests::schema_59_evans_prepared_order_rebuilds_and_issued_run_stays_pinned
    check_boundary review::tests::grouped_study_requires_the_canonical_route_but_replays_accepted_commands
    check_boundary opening_miss::tests::acceptance_is_independent_of_active_study
    check_boundary review::tests::tactical_answer_replay_owns_the_cutover_reply
    check_boundary study_card_actions::tests::bury_replays_across_reopen_and_returns_via_tomorrows_prepared_order
    check_boundary study_card_actions::tests::scheduled_opening_mark_ignores_prefix_and_keeps_notes_behind_disclosure
    check_boundary study_card_actions::tests::personal_tactic_editor_uses_published_moves_even_if_annotations_are_invalid
    check_boundary preview_tests::personal_tactic_rename_preserves_learning_and_replays_without_engine
    check_boundary study_card_actions::tests::prepared_tactic_edit_rechecks_newly_blind_study_before_writing
    check_boundary study_card_actions::tests::removing_a_game_tactic_requires_consent_for_the_new_blind_attempt
    check_boundary study_card_actions::tests::removing_an_unissued_game_review_withdraws_its_prepared_offer
    check_boundary study_card_actions::tests::study_summary_caps_inspection_of_held_pending_cards
    check_boundary opening_reply_edit::tests::reply_edit_bounds_the_selected_and_other_published_routes
    check_boundary opening_reply_job::tests::removal_publishes_one_shared_prefix_and_preserves_accepted_history
    check_boundary opening_reply_job::tests::schema_52_reclaims_only_unpublished_queue_rows_from_saved_reply_jobs
    check_boundary preview_tests::direct_opening_edit_tags_current_http_receipt_and_preserves_legacy_replay
    check_boundary queue_store::tests::opening_daily_preparation_and_selection_cannot_read_study_state
    check_boundary review::tests::first_answer_uses_addressed_queue_membership_amid_unpublished_slots
    check_boundary review::tests::pending_next_and_again_work_stays_bounded_as_catalog_grows
    check_boundary db::interactive::study::name_deadline_witness::issued_current_survives_a_slow_optional_catalog_name
    check_boundary preview_tests::routed_required_reads_survive_optional_dispatch_deadline
    check_boundary preview_tests::study_current_and_opening_label_have_independent_admission
    check_boundary opening_line::tests::addressed_repertoire_label_and_answer_are_independent_at_the_same_position
    check_boundary opening_line::tests::prepared_opening_and_receipt_do_not_depend_on_card_titles
    check_boundary opening_line::tests::singleton_context_caps_authoritative_payload_on_issue_and_resume
    check_boundary preview_tests::tactical_study_acceptance_and_resume_do_not_read_catalog_titles
    check_boundary db::interactive::study::name_deadline_witness::tactical_current_reads_no_catalog_title_columns
    check_boundary preview_tests::study_preparation_start_failure_leaves_health_and_context_available
    check_boundary preview_tests::repertoire_page_rejects_another_dataset_without_returning_choices
    check_boundary preview_tests::library_repertoire_reads_reject_a_stale_dataset
    check_boundary preview_tests::private_browser_uses_shared_routes_under_existing_admission
    check_boundary drill::tests::selected_line_recalls_its_own_branch_without_writing_learning
    check_boundary daily_store::add_new::tests::focused_slot_request_stays_fulfilled_at_zero_after_next_uses_the_slot
    check_boundary daily_store::tests::focused_line_uses_ordinary_intake_and_preserves_competing_moves
    check_boundary preview_tests::study_addition_receipts_stay_with_the_original_dataset
    check_boundary preview_tests::opening_focus_reads_require_the_observed_dataset
    check_boundary daily_store::tests::focused_repertoire_preserves_its_saved_rank_when_unrelated_routes_are_unavailable
    check_boundary daily_store::tests::focused_availability_uses_the_published_line_and_leaves_stop_available
    check_boundary daily_store::tests::focused_availability_bounds_the_exact_lead_in_witness
    check_boundary daily_store::tests::focused_availability_and_issuance_include_a_later_authored_occurrence
    check_boundary daily_store::tests::delayed_focused_stop_preserves_todays_grouped_continuation
    check_boundary daily_store::tests::focused_pending_recovers_own_interruption_and_leaves_ordinary_again_queued
    check_boundary drill::tests::color_drill_rotates_and_replays_filters_at_the_introduction_boundary
    check_boundary preview_tests::drill_commands_share_ingress_deadline_and_fence_session_replacement
    check_boundary drill::tests::replay_preserves_branch_and_consumes_zero_learning_or_queue_work
    check_boundary drill::tests::indexed_opening_readers_skip_retained_unavailable_paths
    check_boundary preview_tests::external_opening_miss_routes_are_absent_from_private_web
    check_boundary games::tests::archive_freshness_is_independent_of_job_status_and_private_acceptance_facts
    check_boundary opening_patterns::tests::prepared_patterns_group_repeated_moves_and_keep_sources_independent
    check_boundary opening_patterns::tests::game_preparation_only_reads_needed_archive_facts
    check_boundary opening_patterns::tests::game_patterns_freshness_tracks_only_the_evidence_facts
    check_boundary opening_patterns::tests::study_patterns_freshness_tracks_graded_plays_in_the_selected_scope
    check_boundary opening_patterns::tests::game_preparation_requires_an_authored_continuation_for_gaps
    check_boundary game_opening_review::tests::review_reads_only_the_addressed_game_and_live_authored_routes
    check_boundary preview_tests::game_feedback_rejects_stale_datasets_before_reads_and_admission
    check_boundary opening_patterns::tests::patterns_schema_migrates_without_rewriting_saved_repertoires
    check_boundary opening_patterns::tests::route_setup_moves_are_not_prepared_answers
    check_boundary opening_patterns::tests::opening_patterns_writer_respects_deadline_and_keeps_shared_lock_budget
    check_boundary opening_patterns::tests::opening_patterns_writer_rejects_a_different_dataset_with_the_same_basis
    check_boundary opening_line::tests::opening_pattern_feed_counts_only_accepted_graded_plays
    check_boundary games::tests::archive_page_reads_only_projected_facts
    check_boundary games::tests::addressed_replay_reads_only_projected_facts
    time npm --prefix ui test -- position_note.test.js games.test.js opening-patterns.test.js opening-variants.test.js opening-analysis.test.js opening-browser.test.js opening-focus.test.js settings.test.js study-card-actions.test.js opening-line.test.js drill.test.js
    check_boundary writer::tests::shutdown_reports_a_failed_claimed_commit_after_the_caller_drops_its_reply
    ;;
  *) printf 'usage: %s [develop|typecheck|boundary]\n' "$0" >&2; exit 2 ;;
esac
