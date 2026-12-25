# soryu-splash

Splash（ローカル推論エンジン）と pi-local-coding を統合した実行環境の試作。設計は local-llm-hub の PR #60 にある `docs/splash-pi-integration-design.md`。

main は既存コードの移植で、動きは移植元と同じ。

| ファイル | 移植元 |
|---|---|
| `engines.py`・`supervisor.py`・`contracts.py`・`observe.py` とテスト、`bin/`、CI | pi-local-coding `f9bcca3` と未コミットの差分（`engines.py` の SHA-256 は `c128c326a783…`。Terminal-Bench 4.1 の従来の測定と同じもの） |
| `bench/tbench41/`・`scripts/tbench.sh` | local-llm-hub `f8dbef8`（ブランチ `disp/j20261224-de1749`） |
