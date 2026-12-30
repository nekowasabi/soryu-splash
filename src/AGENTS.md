# 変更時の検査

| 判断が必要な変更 | 判定する実装 | 回帰テスト |
|---|---|---|
| Git の表示と検証の区別 | `commands::git_inspection` | `tests/agent.rs` の `a_final_git_inspection_preserves_but_cannot_create_a_verification` |
| 推論強度の既定値と明示値の引き継ぎ | `Effort::default` と `bench/practical.py` の `DEFAULT_EFFORT` | `tests/cutover.rs` の `print_forwards_default_and_explicit_effort_and_priority` と `test_concurrency_probe.py` の `test_launch` |
