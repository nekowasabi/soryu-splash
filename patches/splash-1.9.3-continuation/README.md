# Splash 1.9.3 continuation

対象は Splash 1.9.3 の `server/` です。soryu が今使っている専用ビルド `~/opt/splash-1.9.3-muse-affine` には適用済みです。変更は `backend.py`・`frontend.py`・`server.py` の3ファイルです。ネイティブ側は無変更です。

## 当て方と戻し方

まず `server/` をバックアップしてから、Splash のルートで当てます。

```sh
cp -R server server.bak
patch -p1 < ~/repos/soryu-splash/patches/splash-1.9.3-continuation/continuation.patch
```

戻すときは、Splash のルートで逆向きに当てます。

```sh
patch -R -p1 < ~/repos/soryu-splash/patches/splash-1.9.3-continuation/continuation.patch
```

当てた後は Splash の再起動が必要です。

## 要求と応答の取り決め

`metrics.continuation` は累計の列です。応答は全体の再解釈で、usage は今回分だけです。

## 制限

思考が開いたまま残り上限があるときは、出力を残り上限で一度切って継続を1回使います。

実機（GPU）では、専用ビルド 1.9.3 で継続1回（出力 100 トークンで切断し、続きを最後まで出力）を確認しました。継続2回と長い出力は未確認です。

## テスト用の写しの作り方

まず `~/tmp/splash-copy` を作り、Splash のルートの `server/` と `install/` をそこへ写し、写しにパッチを当ててテストします。`SPLASH_SERVER_ROOT` には写しの親、`SPLASH_TOKENIZER` にはモデルのディレクトリを指定し、Python は Splash 付属の `python/bin/python3` を使います。

```sh
# Splash のルートで写しを作る
mkdir -p ~/tmp/splash-copy
cp -R server install ~/tmp/splash-copy
# 写しにパッチを当てる（soryu-splash の作業ツリーのパス）
(cd ~/tmp/splash-copy && patch -p1 < ~/repos/soryu-splash/patches/splash-1.9.3-continuation/continuation.patch)
# 写しでテストする
SPLASH_SERVER_ROOT=~/tmp/splash-copy SPLASH_TOKENIZER=~/models/muse-glimmer-1.5-mixed ./python/bin/python3 -B -m unittest discover -s ~/repos/soryu-splash/patches/splash-1.9.3-continuation -v
```
