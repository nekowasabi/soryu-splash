# AFBR の結果報告

| 報告の規則 | 実装と検証 |
|---|---|
| 実務6問の合格は回帰確認として報告する。未知課題の解決率と反証の信頼性は、各指標の変更前後を直接比較できるまで改善を主張しない。 | `practical_report.summarize_regression` が `regression_passed` と、両指標の `not_measured` を返す。`test_practical_report.py` が改善A〜Eの保存結果でこの区別を検証する。 |
