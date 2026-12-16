# Scarlet unikernel mode 第2段階 作業記録

> 過去の記録。現在の実行モデルと検証結果は [UNIKERNEL_STD.md](UNIKERNEL_STD.md) 第11章を参照。

対象: ブランチ `work/unikernel-review`、作業ツリー。第1段階の結論と「最初の一手」は `UNIKERNEL_REVIEW.md` を参照。コミット・push はしていない。

## 1. 実施した増分

第1段階レポートの「最初の一手」のうち、優先度1の **任意 ABI の feature 化** を実装した。通常構成（default）では従来どおり全 ABI を有効にし、feature を切るとモジュール・initcall 登録・コード生成がリンク対象から外れる。

- **事実（着手前）**: `kernel/Cargo.toml` の `default` は `network`, `user-fpu`, `user-vector`, `hypervisor`, `limine` のみで、ABI を切り替える feature はなかった。`kernel/src/abi/mod.rs` は `android`, `linux`, `scarlet`, `xv6` を無条件に公開し、各 ABI 内の `late_initcall!` / `driver_initcall!` 登録も無条件にコンパイルされていた。
- **実装方針（判断）**:
  - `abi-linux`, `abi-android`, `abi-xv6` を追加し、`default` に含めて通常構成の挙動を変えない。
  - `abi-android = ["abi-linux"]` とし、Android ABI は Linux ABI を要求する。加えて `lib.rs` に `abi-android` かつ `abi-linux` 無効時の `compile_error!` を置いた（通常の Cargo では依存 feature により先に Linux が有効になる）。
  - Scarlet native ABI（`abi/scarlet`）は `Task` の既定 ABI として無条件に使われているため、今回は常時有効のまま残した。
  - ABI feature を切った状態でもビルドできるよう、ABI 外から Linux ABI を直接参照していた箇所を cfg ゲートまたは明示的なエラー返却に変更した。
  - initcall 登録は各 ABI モジュール内にあるため、`abi/mod.rs` でモジュール宣言自体を cfg ゲートすることで登録もコンパイル対象から外れる。

### 1.1 kernel の変更

- `kernel/Cargo.toml`
  - `default` に `abi-linux`, `abi-android`, `abi-xv6` を追加。
  - feature 定義 `abi-linux = []`, `abi-android = ["abi-linux"]`, `abi-xv6 = []` を追加。
- `kernel/src/abi/mod.rs`
  - `android` を `#[cfg(feature = "abi-android")]`、`linux` を `#[cfg(feature = "abi-linux")]`、`xv6` を `#[cfg(feature = "abi-xv6")]` でゲート。`scarlet` は無条件のまま。
  - 各 ABI 内の initcall 登録（Linux の `late_initcall!(register_linux_abi)` / KVM デバイス・cgroup・device_tree・power_supply の `driver_initcall!`、Android の `late_initcall!(register_android_abi)` / binder filesystem・security、xv6 の `late_initcall!(register_xv6_abi)`）は、モジュールごと外れるため登録されなくなる。
- `kernel/src/lib.rs`
  - `crate::abi::linux::generic::mm::configure_page_size(boot.cmdline)` を `#[cfg(feature = "abi-linux")]` でゲート。
  - `abi-android` かつ `not(abi-linux)` の `compile_error!` を追加。
- `kernel/src/task/mod.rs`
  - `linux_signal_state` フィールドと初期化を `#[cfg(feature = "abi-linux")]` でゲート。
  - 終了時の Linux futex waiter 削除・clear-child-tid の futex wake 呼び出しを `#[cfg(feature = "abi-linux")]` でゲート。
  - `discards_process_control()` は `abi-linux` 無効時に `false` を返す fallback にした（Linux 信号状態が存在しないため）。
  - `clear_child_tid` フィールドと `set_linux_clear_child_tid` / `clear_linux_child_tid_on_exit` は ABI 型に依存しない最小状態なので残した。ただし `abi-linux` 無効時は futex wake を行わない。
- `kernel/src/arch/aarch64/hv/vm.rs`, `kernel/src/arch/riscv/hv/vm.rs`
  - `VcpuObject` の `Drop` から `abi::linux::device::kvm::free_vcpu_run_page(self)` を呼ぶ箇所を `#[cfg(feature = "abi-linux")]` でゲート。KVM デバイスは Linux ABI 側で登録されるため、無効時は解放対象の KVM 状態も存在しない。
- `kernel/src/executor/syscall.rs`
  - `sys_environment_spawn` の `SpawnPlacement::NewSessionWithTerminal` 処理（`abi::linux::device::tty::unclaimed_terminal` / `attach_controlling_terminal`）を `#[cfg(feature = "abi-linux")]` でゲート。
  - `abi-linux` 無効時に `NewSessionWithTerminal` が指定された場合は、端末を紐付けずに spawn するのではなく `"controlling terminal requires the abi-linux feature"` エラーを返すようにした（挙動変更点。後述の判断待ち参照）。
- `kernel/src/test.rs`, `kernel/src/abi/linux/generic/test_support.rs`, `kernel/src/shield/access.rs`
  - `syscall_frame` テストヘルパを Linux ABI モジュールから共通テストモジュール `crate::test` へ移動し、`abi::linux::generic::test_support::syscall_frame` はそこへの re-export にした。
  - これにより network 有効・`abi-linux` 無効でも `shield/access.rs` の handle 転送テストがコンパイルできる。既存の Linux ABI テストの呼び出しパスは維持した。
- テストの cfg ゲート（Linux ABI ヘルパを直接使うテストのみ）
  - `kernel/src/executor/environment_tests.rs`: 6 テスト（`unshare_newnet_requires_network_authority_and_enters_a_fresh_domain`, `mount_namespace_preserves_environment_through_fork_exec_and_failed_exec`, `unshare_rejects_unknown_flags_without_changes_and_private_mounts_stay_private`, `linux_tmpfs_mount_enforces_flags_options_and_native_mount_authority`, `linux_tmpfs_mount_applies_root_identity_options_to_the_new_filesystem`, `shared_mount_accepts_null_filesystem_type_and_creates_native_peer_group`）。
  - `kernel/src/fs/vfs_v2/drivers/ext2/tests.rs`: 3 テスト（`ext2_fd_chmod_chown_preserve_grown_directory_and_regular_file_sizes`, `ext2_unsupported_rename_exchange_syscall_preserves_both_entries`, `ext2_dac_native_and_linux_open_survive_remount`）。
  - `kernel/src/fs/vfs_v2/capability_files.rs`: 1 テスト（`published_capabilities_are_view_scoped_and_cannot_gain_write_access`）。
  - `kernel/src/shield/access.rs`: 1 テスト（`physical_seat_open_requires_authority_across_filesystems`）。

### 1.2 通常ビルドの feature 指定更新

Cargo の `default-features = false` を使う既存のビルド設定は、新しい ABI feature を明示しないと従来より ABI が減るため、従来と同じ ABI 構成を維持するよう feature を追加した。

- `projects/aarch64-limine-crosvm/scarlet.toml`
- `projects/aarch64-limine-full/scarlet.toml`
- `projects/aarch64-limine-microvm/scarlet.toml`
- `projects/riscv64-limine-full/scarlet.toml`
- `projects/riscv32-sbi-desktop/scarlet.toml`
- `projects/aarch64-user-ios-desktop/scarlet.toml`
- `projects/aarch64-user-ios-minimum/scarlet.toml`, `projects/aarch64-user-ios-minimum/bsp/Cargo.toml`
- `projects/aarch64-user-linux-minimum/scarlet.toml`, `projects/aarch64-user-linux-minimum/bsp/Cargo.toml`
- `projects/aarch64-user-macos-containers/scarlet.toml`, `projects/aarch64-user-macos-containers/bsp/Cargo.toml`
- `projects/aarch64-user-macos-full/scarlet.toml`, `projects/aarch64-user-macos-full/bsp/Cargo.toml`
- `Makefile.toml`（`test-kernel-riscv32` の `--features`）
- `tests/bluetooth/fixture/Cargo.toml`
- `tests/loader-smoke/build-kernel.sh`（生成する Cargo.toml）
- `tools/test-network-management.py`, `tools/test-network-perf.py`（生成する Cargo.toml）
- `docs/kernel/README.md`（feature の説明と `default-features = false` の移行注意）

## 2. ビルド・テスト確認

環境: `/home/hatch/.cargo/bin` の `rustc 1.94.0-nightly (0e8999942 2025-12-30)` / `cargo 1.94.0-nightly (94c368ad2 2025-12-26)`。`kernel` ディレクトリで実行。`cargo-scarlet` / `nix` / `rustfmt` はこの環境に無いため、プロジェクト全体のリンクビルドと fmt チェックは未実施（理由は後述）。

### 2.1 着手前の基準値

| コマンド | 結果 |
| --- | --- |
| `cargo check --locked`（default, riscv64 JSON target） | 成功（`Finished dev profile`、警告 447 件、エラー 0） |
| `cargo check --locked --no-default-features --features "user-fpu,user-vector,hypervisor,limine"`（network 無効の参考値） | 失敗、`115 previous errors; 49 warnings emitted` |

### 2.2 実装後の確認結果

すべて `kernel` で実行し、`--locked` を付けた。

| 構成 / コマンド | 結果 |
| --- | --- |
| 通常構成 riscv64: `cargo check --locked` | 成功、エラー 0 |
| 通常構成 riscv64 テスト: `cargo check --locked --tests` | 成功、エラー 0 |
| 通常構成 aarch64: `cargo check --locked --target targets/aarch64-unknown-none-elf.json` | 成功、エラー 0 |
| 任意 ABI 全無効 riscv64: `cargo check --locked --no-default-features --features "network,user-fpu,user-vector,hypervisor,limine"` | 成功、エラー 0（警告 333） |
| 任意 ABI 全無効 riscv64 テスト: 上記に `--tests` | 成功、エラー 0（警告 432） |
| 任意 ABI 全無効 aarch64: `cargo check --locked --target targets/aarch64-unknown-none-elf.json --no-default-features --features "network,user-fpu,user-vector,hypervisor,limine"` | 成功、エラー 0 |
| 任意 ABI 全無効 aarch64 テスト: 上記に `--tests` | 成功、エラー 0 |
| `abi-linux` のみ: `--no-default-features --features "network,user-fpu,user-vector,hypervisor,limine,abi-linux"` | 成功、エラー 0 |
| `abi-xv6` のみ: `--no-default-features --features "network,user-fpu,user-vector,hypervisor,limine,abi-xv6"` | 成功、エラー 0 |
| `abi-android` 指定（`abi-linux` が自動有効）: `--no-default-features --features "network,user-fpu,user-vector,hypervisor,limine,abi-android"` | 成功、エラー 0 |
| riscv32 の Makefile テスト構成: `cargo check --locked --target targets/riscv32ima-unknown-none-elf.json --no-default-features --features "linux-boot,network,sync-debug,abi-linux,abi-android,abi-xv6"` | 成功、エラー 0（警告 413） |
| network 無効・ABI 有効（比較用）: `--no-default-features --features "user-fpu,user-vector,hypervisor,limine,abi-linux,abi-android,abi-xv6"` | 失敗、`115 previous errors; 49 warnings emitted`（着手前と同数。network 側は未修正） |
| network 無効・任意 ABI 無効: `--no-default-features --features "user-fpu,user-vector,hypervisor,limine"` | 失敗、`44 previous errors; 42 warnings emitted` |

### 2.3 initcall / コード生成からの除外確認

任意 ABI 無効構成（`network,user-fpu,user-vector,hypervisor,limine`、riscv64）で `cargo rustc --lib --locked ... -- --emit=obj` を実行し、生成されたオブジェクトファイル（`kernel/target/riscv64gc-unknown-none-elf/debug/deps/scarlet-9e02ba65be32dcd1.o`、約 274 MB）のシンボルを `nm -C --defined-only` で確認した。

- 定義シンボル総数: 1,714,948。
- `abi::(linux|android|xv6)` / `LinuxAbi` / `AndroidExtensions` / `Xv6Riscv64Abi` / `register_(linux|android|xv6)_abi` に一致するシンボル: 0 件。
- `abi::scarlet` に一致するシンボル: 66 件。
- シンボル名に `linux` / `android` / `xv6` を含む initcall 関連シンボル: 0 件。

コード生成は `cargo rustc --emit=obj` で約 6 分かかったため、通常の確認は `cargo check` で行うのが現実的である。リンク後の最終イメージでのセクション/サイズ計測はまだ行っていない。

### 2.4 その他の確認

- `python3 -m py_compile tools/test-network-management.py tools/test-network-perf.py`: 成功。
- 変更した TOML ファイルの `python3 -m tomllib` パース: すべて成功。
- `git diff --check`: 成功（空白エラーなし）。
- `cargo fmt -- --check`: 実行不可（`error: 'cargo-fmt' is not installed for the toolchain 'nightly-2025-12-31-x86_64-unknown-linux-gnu'`）。rustfmt 未導入のため未確認。手動では既存の整形に合わせている。
- `cargo scarlet build` / 各プロジェクトの完全ビルド: この環境に `cargo-scarlet` と `nix` が無いため未実施。各プロジェクトの `scarlet.toml` と明示 feature のみ更新・TOML 検証した。

## 3. 通常ビルドを壊していないか

- `kernel` の default 構成は riscv64（lib とテスト）・aarch64（lib）で `cargo check --locked` が成功し、エラー 0。既存の警告数は run ごとに変動するが新規エラーはない。
- リポジトリ内の `default-features = false` な既存構成（各プロジェクトの `scarlet.toml`、ホスト BSP の `Cargo.toml`、テスト/ツールの生成 Cargo.toml、Makefile の riscv32 テスト）には `abi-linux`, `abi-android`, `abi-xv6` を明示追加し、従来の「全 ABI がコンパイルされる」挙動を維持した。
- 挙動上の差分: `abi-linux` を明示的に無効にした構成では、`SpawnPlacement::NewSessionWithTerminal` がエラーになり、Linux ABI の syscall/ioctl/proc/socket とデバイス連携が存在しなくなる。default 構成では変化しない。
- 未確認範囲: 実際の BSP リンク、QEMU 実行、ホスト向け `hosted` ビルド、外部リポジトリの `default-features = false` 利用者。外部利用者は新しい ABI feature を明示しないと Linux/Android/xv6 ABI が消えるため、移行注意を `docs/kernel/README.md` に記載した（互換性判断は「判断待ち」参照）。

## 4. 残課題と次の一手

1. **network feature 無効時の解消（優先度2、未着手）**
   - 着手前の network 無効（ABI 有効・全 default から `network` のみ外したもの）のエラー数は 115 だった。今回の ABI feature 化後も同じ構成では 115 のまま（network 側は触っていない）。
   - 参考として、network 無効かつ任意 ABI 無効にすると 44 エラーまで減る。内訳は `drivers/usb/cdc_ncm.rs` 11、`drivers/network/virtio_net.rs` 9、`ipc/syscall.rs` 5、`drivers/usb/xhci/mod.rs` 4、`task/mod.rs` / `executor/syscall.rs` / `executor/environment.rs` 各 3、`syscall/mod.rs` / `fs/vfs_v2/drivers/tmpfs/mod.rs` 各 2、`lib.rs` / `drivers/special/net_profile.rs` 各 1。
   - 次の一手は第1段階レポートの 3.1 のとおり、ローカルソケット（`network::local`）と IP スタックを分離し、`Task.network` / `Environment.network` / executor の network domain 生成 / tmpfs の socket ファイル / `drivers/network|usb cdc_ncm` / syscall 表を feature でゲートし、無効時は `ENOSYS`/`EOPNOTSUPP` 相当を返すこと。まずは driver と network domain の参照を消すと 44 エラーから減らせる見込み。
2. **リンク・サイズ計測**
   - 今回は object ファイルのシンボル確認まで。BSP で実リンクして `.text`/`.rodata`/`.initcall.*` と起動イメージサイズを default 構成と比較するには `cargo-scarlet` と Nix 環境が必要。
3. **ABI 内部の細分化**
   - 現在は ABI 単位の feature のみ。Linux ABI 内の device（KVM/evdev/tty/fuse）、generic の netlink/socket/proc などをさらに分けるには、Linux ABI のコード分割と feature 追加が必要。
   - `abi-linux` 無効時に `Task` の `clear_child_tid` フィールドとメソッドを残している。将来 `Task` を ABI 非依存のコアと拡張に分けるなら、ここも ABI 側へ移す候補。
4. **unikernel mode 骨格（優先度3、未着手）**
   - `unikernel` feature と直接関数呼び出し入口、`start_kernel` からメモリ準備のみ共有して `unikernel_entry` へ分岐する構成はまだ入れていない。network 無効化と組み合わせて検証できる状態にするのが先。
5. **CI チェック案**
   - `kernel` で少なくとも `cargo check --locked`（default）と、任意 ABI を外した構成（riscv64 / aarch64、`--tests` 含む）を回す。
   - 可能なら `cargo rustc --emit=obj` またはリンク後オブジェクトで `abi::linux`/`android`/`xv6` と initcall シンボルが無いことを確認する。

## 5. 判断待ち

- **`NewSessionWithTerminal` と端末制御の配置**: `unclaimed_terminal` / `attach_controlling_terminal` は現在 `abi/linux/device/tty.rs` にあるが、native の spawn からも使われている。今回 `abi-linux` 無効時は明示エラーにした。端末の controlling-session 管理を ABI 非依存の `device/char/tty` 側へ移して native の端末 spawn を `abi-linux` 無しでも維持するか、現状どおり Linux ABI 必須の機能として扱うかを決めたい。
- **外部利用者向けの後方互換**: `default-features = false` を使う外部プロジェクトは、新しい `abi-linux`/`abi-android`/`abi-xv6` を明示しないと Linux 等の ABI が消える。リポジトリ内はすべて更新したが、外部互換をどう扱うか（移行ガイドのみでよいか、別 feature 名や default 挙動の別手段を用意するか）は判断が必要。
- **`abi-scarlet` の扱い**: Scarlet native ABI は `Task` の既定 ABI として常時有効にした。将来完全に ABI を外す unikernel 構成を目指すなら、`Task` の既定 ABI を差し替え可能にして `abi-scarlet` feature も切り離す必要がある。今回の範囲に含めるかは未決。
- **ABI 無効時の Task 状態**: Linux signal/futex 連携は cfg で消したが、`clear_child_tid` フィールドとメソッドは残した。ABI 非依存のコア状態として残すか、`abi-linux` 無効時に完全に消すかは今後の Task 分割方針次第。
- **プロジェクト manifest の table 形式 feature の意味**: `projects/*/scarlet.toml` の table 形式に `abi-linux = true` 等を追記した。`cargo-scarlet` が table の未指定 feature を default からどう扱うかはこの環境でツールを実行して確認できていないため、CI または開発環境で `cargo scarlet check` による検証が必要。

## 6. 第3段階: network feature 無効時のビルド修正

対象: 同じ worktree（ブランチ `work/unikernel-review`）。第2段階の未コミット diff を残したまま、その上に積んだ。コミット・push はしていない。

### 6.1 実施経過とエラー数の推移

着手時の基準は第2段階の記録どおりで、`kernel` ディレクトリで確認した。

- 事実: network 無効・任意 ABI 無効 `--no-default-features --features "user-fpu,user-vector,hypervisor,limine"` は 44 エラー。
- 事実: network 無効・任意 ABI 有効 `--no-default-features --features "user-fpu,user-vector,hypervisor,limine,abi-linux,abi-android,abi-xv6"` は 115 エラー。

今回の作業では、まず network 無効・任意 ABI 無効を 0 エラーにし、その後 ABI 有効側も 0 エラーにした。作業中の短い確認結果は次のとおり（riscv64 JSON target、lib のみ、`--locked`）。

| 段階 | network 無効・ABI 無効 | network 無効・ABI 有効 |
| --- | --- | --- |
| 着手時 | 44 エラー | 115 エラー |
| task / environment / executor / syscall / tmpfs / driver のゲート後 | 2 エラー（`executor/syscall.rs` の spawn の network コピー漏れ） | 未計測 |
| 上記漏れ修正後 | 0 エラー | 71 エラー（非 ABI 側の解消で 44 減） |
| Linux socket 無効実装と proc/quota/fs ゲート後 | 0 エラー | 7 エラー |
| fs の socket ioctl ゲート後 | 0 エラー | 0 エラー |

テスト（`--tests`）は上記の lib 修正後に network 無効・ABI 無効で 17 エラー（network 依存テストの cfg 漏れ）が出たため、該当テストを `#[cfg(feature = "network")]` でゲートして 0 エラーにした。network 無効・ABI 有効のテストでは `fs.rs` の socket FIONBIO テスト 1 件が追加で失敗したため、同様にゲートして 0 エラーにした。

### 6.2 実装したこと（ファイル単位）

#### 6.2.1 task / environment / executor

- `kernel/src/task/mod.rs`
  - `Task.network` フィールド、初期化、clone 時のコピー、`new_exec_image()` のコピー、`network()` / `set_network()` を `#[cfg(feature = "network")]` でゲート。network 無効時はタスクに network domain を持たない。
- `kernel/src/executor/environment.rs`
  - `EnvironmentState.network`、初期化、`set_network()` / `network()` を `#[cfg(feature = "network")]` でゲート。
- `kernel/src/executor/executor.rs`
  - Environment の network を exec image に引き継ぐ処理と、exec コミット時の network フィールド swap を `#[cfg(feature = "network")]` でゲート。
- `kernel/src/executor/syscall.rs`
  - `sys_environment_isolate_network` / `sys_environment_create_veth` / `sys_environment_configure_ipv4` を network 無効時は `Err("network feature is disabled")` で返すようにした（network 有効時は従来処理）。
  - `sys_environment_spawn` の child への network コピーを `#[cfg(feature = "network")]` でゲート。第2段階で追加済みの terminal 関連の `abi-linux` ゲートはそのまま維持した。
- `kernel/src/lib.rs`
  - 起動時の init task への root network 設定 `task.set_network(...)` を `#[cfg(feature = "network")]` でゲート。

#### 6.2.2 syscall 表と IPC

- `kernel/src/syscall/mod.rs`
  - network 無効時のみ、socket / network の 24 syscall に対して同名の stub を `network_stubs` モジュールで定義し、PC を進めて `-(38isize) as usize`（ENOSYS 相当）を返す。syscall 番号自体はデコード可能なまま残す。
  - network 有効時の import と処理は変えていない。
- `kernel/src/ipc/syscall.rs`
  - `sys_socket_send_handle` / `sys_socket_recv_handle` / `sys_socket_send_handle_and_data` / `sys_socket_recv_handle_and_data` は network 無効時に PC を進めて ENOSYS 相当を返す。network 有効時の本体は `#[cfg(feature = "network")]` ブロック内に維持した。
  - `socket_ipc_error_result` は network 無効の lib ビルドで未使用警告になるため `#[cfg_attr(not(feature = "network"), allow(dead_code))]` を付けた（既存のテストは残している）。
  - 事実: この時点では `network::local` は分離しておらず、network feature 無効とともにローカルソケット IPC と handle 転送は利用不可になる。

#### 6.2.3 VFS / tmpfs

- `kernel/src/fs/vfs_v2/drivers/tmpfs/mod.rs`
  - `TmpFileObject.socket_ref` と `NetworkManager` import、socket ファイル用の `new_socket`（network 有効版）を `#[cfg(feature = "network")]` でゲート。
  - network 無効時の `new_socket` は socket 参照を持たない通常ファイルオブジェクト相当を返し、`read_socket` / `write_socket` は `StreamError::NotSupported` を返す（明示的な未対応エラー）。通常ファイル・ディレクトリ・デバイスの処理は変えていない。

#### 6.2.4 ドライバ

- `kernel/src/drivers/mod.rs`
  - `drivers::network` モジュール宣言を `#[cfg(feature = "network")]` でゲート。
- `kernel/src/drivers/special/mod.rs`
  - `/dev/net_profile` ドライバのモジュール宣言を `#[cfg(feature = "network")]` でゲート。
- `kernel/src/drivers/usb/mod.rs`
  - `cdc_ncm` モジュール宣言を `#[cfg(feature = "network")]` でゲート。
- `kernel/src/drivers/usb/xhci/mod.rs`
  - USB CDC-NCM 関連の型（DMA バッファ、runtime、transport）、メソッド、診断ログ、切断処理、転送イベント処理、CDC-NCM の MAC テスト、`net_profile` 呼び出しを `#[cfg(feature = "network")]` でゲート。CDC-NCM 以外の xHCI（HID / mass storage / hub など）は network 無効でも残る。
- `kernel/src/drivers/virtio/mod.rs`
  - `next_net_device_name()` と `NET_COUNTER` を `#[cfg(feature = "network")]` でゲート。
- `kernel/src/drivers/virtio/pci.rs`
  - `VirtioNetDevice` と net 用 ID の登録・probe 処理をゲート。network 無効時は net 用 ID を id_table に追加せず、probe に来た場合は `"virtio network device requires the network feature"` を返す。
- `kernel/src/drivers/virtio/device/mod.rs`
  - MMIO VirtIO の Net 分岐と `VirtioNetDevice` import をゲート。network 無効時は未対応であることをログ出力して登録しない。

#### 6.2.5 Linux ABI（network 無効・ABI 有効の解消）

- `kernel/src/abi/linux/generic/mod.rs` と新規 `kernel/src/abi/linux/generic/socket_disabled.rs`
  - network 無効時は `generic::socket` を `socket_disabled.rs` に差し替える。
  - `sys_socket` など Linux socket syscall 17 個は PC を進めて `errno::to_result(errno::ENOSYS)` を返す。
  - `netlink` の `from_object` / `interface_ioctl` / `proc_net_text` はネットワーク状態を持たないため `None` を返す（`/proc/net` のルーティング情報なし）。
  - `uevent::visible` は network 有効時の実装と同じ `/dev` 可視性判定を残した（device_tree と devtmpfs が network 非依存で使うため）。
- `kernel/src/abi/linux/generic/fs.rs`
  - socket の interface ioctl クエリ、`FIOASYNC` の socket 分岐、socket 固有の `FIONBIO` 分岐を `#[cfg(feature = "network")]` でゲート。network 無効時は `is_socket = false` として通常ファイルの `FIONBIO` 経路へ進む。
  - `socket_fionbio_updates_linux_status_flags_and_validates_user_pointer` テストを `#[cfg(feature = "network")]` でゲート。
- `kernel/src/abi/linux/generic/proc.rs`
  - `unshare` / `clone` の `CLONE_NEWNET` は network 無効時は処理変更前に `EOPNOTSUPP` を返す。network 有効時の認可チェックと domain 生成は維持。
- `kernel/src/abi/linux/generic/quota.rs`
  - `/proc/net/xt_quota/` の実装を network 有効時のみにし、network 無効時は `path_metadata` が `None`、open は `ENOENT` を返す。

#### 6.2.6 network 依存テストの cfg ゲート

- `kernel/src/executor/environment_tests.rs`: network を使うテスト 2 件と、Task/Environment の network フィールド参照 2 箇所を `feature = "network"` でゲート。
- `kernel/src/fs/vfs_v2/drivers/tmpfs/tests.rs`: `test_socket_file_creation` をゲート。
- `kernel/src/object/handle/syscall.rs`: socket control テストモジュール全体（`socket_ctl` と ICMP ソケットを使うため）を `all(test, feature = "network")` でゲート。
- `kernel/src/shield/socket.rs`: LocalSocket を使うテスト 1 件と network import をゲート。Shield ラベル本体のテストは network 無効でもビルドされる。

### 6.3 ビルド・テスト確認コマンドと結果

すべて `kernel` ディレクトリで、`/home/hatch/.cargo/bin` の cargo を使用し、`--locked` を付けて実行した。実行は `cargo check` のみで、QEMU 起動・リンク後イメージの確認は行っていない（`cargo-scarlet` / `nix` は環境に無いまま）。

| 構成 | コマンド（`cargo check --locked` に続くもの） | 結果 |
| --- | --- | --- |
| 通常 riscv64 lib | なし | 成功、エラー 0 |
| 通常 riscv64 tests | `--tests` | 成功、エラー 0 |
| 通常 aarch64 lib | `--target targets/aarch64-unknown-none-elf.json` | 成功、エラー 0 |
| 通常 aarch64 tests | `--target targets/aarch64-unknown-none-elf.json --tests` | 成功、エラー 0 |
| network 無効・ABI 無効 riscv64 lib | `--no-default-features --features "user-fpu,user-vector,hypervisor,limine"` | 成功、エラー 0（着手前 44 エラー） |
| network 無効・ABI 無効 riscv64 tests | 上記 + `--tests` | 成功、エラー 0（途中 17 エラー → 0） |
| network 無効・ABI 無効 aarch64 lib | `--target targets/aarch64-unknown-none-elf.json --no-default-features --features "user-fpu,user-vector,hypervisor,limine"` | 成功、エラー 0 |
| network 無効・ABI 無効 aarch64 tests | 上記 + `--tests` | 成功、エラー 0 |
| network 無効・ABI 有効 riscv64 lib | `--no-default-features --features "user-fpu,user-vector,hypervisor,limine,abi-linux,abi-android,abi-xv6"` | 成功、エラー 0（着手前 115 エラー） |
| network 無効・ABI 有効 riscv64 tests | 上記 + `--tests` | 成功、エラー 0（途中 2 エラー → 0） |
| network 無効・ABI 有効 aarch64 lib | `--target targets/aarch64-unknown-none-elf.json --no-default-features --features "user-fpu,user-vector,hypervisor,limine,abi-linux,abi-android,abi-xv6"` | 成功、エラー 0 |
| network 無効・ABI 有効 aarch64 tests | 上記 + `--tests` | 成功、エラー 0 |

補足:

- 事実: network 無効・ABI 無効の riscv64 lib では警告 333 件が出るが、エラーは 0。既存の未使用 import などが多く、今回のゲートでは新たなビルドエラーは出していない。
- 事実: `git diff --check` は成功（空白エラーなし）。
- 未確認: `cargo fmt -- --check` は rustfmt が環境に無く実行できない（第2段階と同じ）。今回追加したコードは既存の整形に合わせて手動で整えている。`cargo clippy`、QEMU 実行、実機/BSP リンクは未実施。

### 6.4 通常ビルドを壊していないか

- 通常構成（default、`network` と全 ABI 有効）は riscv64 lib/tests と aarch64 lib/tests の 4 構成すべてでエラー 0。既存の挙動を変える条件分岐は `#[cfg(feature = "network")]` / `#[cfg(not(feature = "network"))]` の内側に閉じており、default では従来のコードパスがそのまま使われる。
- ただし次の点は通常構成でも差分として存在するため、確認範囲として記録する。
  - `drivers/virtio/pci.rs` の PCI id_table は、network 有効時は従来どおり先頭に net ID を入れる（`insert(0, ...)`）が、構築方法を `vec!` から可変 Vec + 条件付き insert に変えた。network 有効時の登録順は従来と同じ。
  - `drivers/usb/xhci/mod.rs` の CDC-NCM 処理は cfg ブロックで囲んだだけで、network 有効時のロジックは変えていない。ただしインデントの整形は手動のため、rustfmt 未実行の差分が残っている。
  - `executor/syscall.rs` の network 無効時エラーは `Err("network feature is disabled")` を返し、既存の `handler!` マクロにより syscall 戻り値は `usize::MAX` になる。network 有効時は従来どおり。
- 挙動が変わるのは network feature を明示的に無効にした構成である。
  - ネットワーク系 syscall（native socket/network 24 個、IP handle 転送 4 個、Linux socket 17 個）は ENOSYS 相当を返す。
  - Linux の `unshare` / `clone` の `CLONE_NEWNET` は `EOPNOTSUPP`、`/proc/net/xt_quota/*` は `ENOENT`。
  - Environment の network 分離/veth/IPv4 設定 syscall はエラー。`Task`/`Environment` に network domain フィールド自体が存在しない。
  - tmpfs の socket ファイル open は socket 参照なしで通常ファイル相当になり、read/write は `NotSupported`。
  - virtio-net / USB CDC-NCM は登録されない。xHCI の HID/storage/hub、virtio の block/gpu/sound/video など非ネットワーク機能は残る。

### 6.5 残課題と次の一手

1. **ローカルソケットと IP スタックの分離（優先度: 高、今回未実施）**
   - 事実: `network::local` と `network::socket` は `network` モジュール配下にあり、`ipc/syscall.rs` の handle 転送、Linux ABI の `AF_UNIX`、tmpfs の socket ファイルがそこへ依存している。今回 network feature を切ると、IP スタックだけでなくローカルソケット IPC も一緒に消える。
   - 提案: `network::local` と socket 抽象（`SocketObject`、`SocketType`、`LocalSocket` など）を IP 非依存のモジュール/feature に切り出し、`network` は IP/ネットワークドライバ用に残す。最小案は `ipc-socket` 相当の feature を追加し、`network` 無効かつ `ipc-socket` 有効で `socketpair` と handle 転送を維持できるようにすること。切り分け前に、今回入れた `ipc/syscall.rs` の ENOSYS stub と `socket_disabled.rs` を外す設計になる。
2. **unikernel feature の骨格（第1段階レポート 5 章、未着手）**
   - 今回 network 無効のビルドが通ったので、次に `unikernel` feature と直接関数呼び出し入口を追加しやすい状態になった。`limine_entry` から `prepare_bare_metal_memory()` だけ共有し、`start_prepared_kernel` を通らずに単一タスク/単一アドレス空間のアプリ入口へ分岐する案は第1段階レポートのとおり。まだ実装・確認していない。
   - 併せて、`Task` / `Environment` から network フィールドを外した今回の cfg を、将来の `Task` 分割（ABI/FS/network/shield を拡張状態へ）に再利用できる。
3. **リンク・サイズ計測**
   - 今回も `cargo check` まで。`cargo-scarlet` / Nix 環境で default と unikernel プロファイルの実リンクを行い、`.text` / `.rodata` / `.initcall.*` / イメージサイズを比較する必要がある。
4. **ABI 内部の細分化**
   - Linux ABI 内部の socket だけでなく、proc/net、quota、netlink、device（KVM など）を個別 feature に分ける余地がある。今回の `socket_disabled.rs` は Linux ABI 全体を network 無効で通す最小の差し替えであり、ABI 内の socket 修復を本実装するものではない。
5. **CI への追加**
   - 次の 4 構成を `kernel` で回すと今回の退行を検出できる。
     - default riscv64 / aarch64（lib と `--tests`）
     - `--no-default-features --features "user-fpu,user-vector,hypervisor,limine"` riscv64 / aarch64（lib と `--tests`）
     - 上記 + `abi-linux,abi-android,abi-xv6` riscv64 / aarch64（lib と `--tests`）
   - 任意で `--emit=obj` のシンボル確認（`network::` / `cdc_ncm` / `net_profile` / `virtio_net` が残らないこと）を追加できる。

### 6.6 判断待ち

- **ローカルソケット IPC を network 無効でも残すか**: 現状は network 無効で `socketpair`・`AF_UNIX`・handle 転送が ENOSYS になる。unikernel やネットワークなしの構成で IPC だけ残したいなら、`network::local` / socket 抽象を別 feature（例: `ipc-socket`）へ切り出す必要がある。今回の要件は「network 無効でビルドが通る」なので、最小変更として network 側に一緒にゲートした。どちらをデフォルトの分離単位にするかは未決。
- **network 無効時のエラーコードの統一**: native syscall 表の stub は負の ENOSYS（`-(38isize) as usize`）、Linux socket は `errno::to_result(ENOSYS)`、executor の network 操作は `Err("network feature is disabled")`（マクロで `usize::MAX`）と表現が分かれている。native の慣習（`usize::MAX` か負の errno か）を決めて統一するかは判断待ち。
- **`uevent::visible` の実装共有**: `socket_disabled.rs` に `/dev` 可視性判定を複製している。device_tree/devtmpfs の Linux デバイス可視性は network 非依存なので、将来的に `abi/linux/generic` の共通モジュールへ移して 1 実装にするのが望ましい。今回の範囲では既存ファイルへの移動を避けて複製した。
- **network 無効時の Linux socket の扱い**: 全 socket syscall を ENOSYS にしている。`AF_INET` だけ `EAFNOSUPPORT` に分けるなど、Linux 互換のエラーコードをどこまで細かく返すかは、ABI テスト要件次第で未決。
- **`unikernel` feature と既存 feature の関係**: `unikernel` を追加する場合、`network` / 任意 ABI / `hypervisor` / `limine` との排他や依存をどう表現するか、default 構成とどう共存させるか（別 feature の追加か、BSP 側の feature 選択だけにするか）を決める必要がある。
- **`cargo-scarlet` / プロジェクト manifest の feature 反映**: 第2段階で追加した `abi-*` と同様、`network = false` を `desktop` 以外のプロジェクトでどう扱うか、`cargo scarlet` で生成される Cargo.toml の feature 選択をこの環境で実行検証できていない。CI/開発環境での確認が必要。

## 7. 第4段階: unikernel mode 最小プロトタイプ骨格

対象: 同じ worktree（ブランチ `work/unikernel-review`）。第2・第3段階の未コミット diff を残したまま、その上に積む。コミット・push はしていない。

### 7.1 方針（着手時点の判断）

- **事実（前提）**: 第3段階で network 無効・任意 ABI 無効のビルドが riscv64/aarch64 の lib と `--tests` でエラー 0 になった。第1段階レポート 5 章のとおり、`start_kernel` は early/driver initcall、`kernel_vm_init`、`lsm::symbol::init_kernel_symbols()`、`start_prepared_kernel`（init タスク、device 探索、VFS/initramfs、`/init` ELF ロード、scheduler 起動）を直列に実行する。
- **実装方針**:
  - `kernel/Cargo.toml` に `unikernel = []` を追加し、`default` には入れない（通常構成の挙動を変えない）。
  - `start_kernel` のメモリ準備（earlyfb 設定、boot CPU 報告、`prepare_bare_metal_memory` による PMM・boot ページテーブル・direct map・FDT・ヒープ・early console）までは共有し、その直後で `#[cfg(feature = "unikernel")]` のときだけ `unikernel::unikernel_entry` を呼んでアプリへ遷移する。`#[cfg(not(feature = "unikernel"))]` の既存経路はそのまま残す。
  - 新規 `kernel/src/unikernel.rs` にアプリ側の最小インターフェースを置く。アプリは BSP 側で `#[unsafe(no_mangle)] pub extern "C" fn scarlet_unikernel_main() -> !` を定義し、`scarlet::unikernel` の直接呼び出し API（コンテキスト、early console、monotonic 時刻、busy delay）を使う。専用ランタイム crate は新設せず、判断待ちとして記録する。
  - タイマーは既存 `KernelTimer` / `get_kernel_timer()` を使わない。RISC-V の `Stimer::new()` は `InterruptManager::get_timer_frequency_hz` を呼び、割り込みコントローラ初期化前の unikernel 経路では使えないため、arch のカウンタ読み出し（AArch64: `cntfrq_el0`/`cntvct_el0` 相当、RISC-V: `rdtime` と FDT の `timebase-frequency`）を直接使う `read_time_ns()` を追加する。割り込みタイマー/割り込み有効化は今回の骨格に含めない。
  - `hosted` と `unikernel` の同時指定は `compile_error!` にする（hosted は独自の実行基盤と std を選び、単一イメージの bare-metal unikernel と両立させない）。network/任意 ABI/hypervisor は無効を推奨するが、コンパイル上の排他にはせず、実行経路から外れるだけにする（段階的な移行を許すため）。

### 7.2 実装したこと（ファイル単位）

- `kernel/Cargo.toml`
  - `unikernel = []` を追加（`default` には入れていない）。
- `kernel/src/lib.rs`
  - `#[cfg(feature = "unikernel")] pub mod unikernel;` を追加。
  - `all(feature = "hosted", feature = "unikernel")` に `compile_error!` を追加。理由: `hosted` は std と独自の実行基盤（worker process / host scheduler）を選び、bare-metal の単一イメージ unikernel とは実行モデルが両立しないため。
  - `start_kernel()` を変更し、`prepare_bare_metal_memory(boot_info)` の直後で分岐する。
    - `unikernel` 有効時: `crate::unikernel::unikernel_entry(boot_info, heap_paddr)` のみを呼ぶ。early/driver initcall、`kernel_vm_init`、`lsm::symbol::init_kernel_symbols()`、`start_prepared_kernel`（init タスク作成・device 探索・network manager・graphics・late initcall・VFS/initramfs・`/init` ELF ロード・scheduler 起動）は実行しない。
    - `unikernel` 無効時: 既存の起動処理をそのまま実行する（`#[cfg(not(feature = "unikernel"))]` ブロック内へ字下げしただけで処理順・内容は不変）。
  - 共通で残した処理: `earlyfb::configure`、`report_boot_cpu_features`、`register_boot_cpu`（boot CPU ID の記録のみ）、`println!` の起動ログ、`prepare_bare_metal_memory`（PMM 初期化、初期ヒープ確保、boot ページテーブル切替、direct map metadata 再配置、FDT 初期化、ヒープ初期化、early console 設定）。
- `kernel/src/unikernel.rs`（新規）
  - アプリ入口の外部シンボル `scarlet_unikernel_main: extern "C" fn() -> !` と型エイリアス `AppEntry = extern "C" fn() -> !` を定義。アプリ/BSP が `#[unsafe(no_mangle)] pub extern "C" fn scarlet_unikernel_main() -> !` を提供する想定。
  - `UnikernelContext { cpu_id, cpu_count, cmdline, heap_start, heap_size }` を `Once` で公開し、`context()` で取得可能にした。`cmdline` は `BootInfo.cmdline`（`Option<&'static str>`）からコピーする。
  - `unikernel_entry(boot_info, heap_paddr)` でコンテキストを設定し、`[unikernel]` ログを出してから `scarlet_unikernel_main()` を直接呼ぶ。
  - アプリ向け直接呼び出し API の骨格:
    - `console_print(core::fmt::Arguments)` / `console_write_str(&str)`: `earlycon::print` を直接呼ぶ。TTY/device framework/正常系コンソール有効化に依存しない。
    - `monotonic_time_ns()`: `crate::arch::timer::read_time_ns()` を直接呼ぶ。
    - `delay_ns(ns)`: arch カウンタを busy-wait する。割り込みタイマーは使わない。クロックが 0（周波数不明）の場合は無限ループを避けて即時返却する。
    - `halt_forever()`: 割り込みを無効化して spin する（scheduler/`arch::instruction::idle()` は使わない）。
    - 既存の `scarlet::print!` / `scarlet::println!` も `NORMAL_CONSOLE_READY == false` のまま early console 経路を使うので併用可能。
- `kernel/src/arch/aarch64/timer.rs`
  - `read_time_ns()` を追加。`read_counter_frequency_hz()`（`cntfrq_el0`）と `read_counter()`（VHE 時 `cntpct_el0`、通常 `cntvct_el0`）から ns を計算する。`KernelTimer` 初期化不要。
- `kernel/src/arch/riscv/timer.rs`
  - `read_time_ns()` を追加。既存 `read_time()`（`rdtime`）と `arch::riscv::fdt::timebase_frequency_hz_from_fdt()` から ns を計算する。`Stimer::new()` が呼ぶ `InterruptManager::get_timer_frequency_hz()` に依存しないため、割り込みコントローラ未初期化でも使える。
- `kernel/src/hosted/timer.rs`
  - `read_time_ns()` を追加（`hosted` ビルド時の API 一貫性のため。`unikernel` と `hosted` は同時指定不可）。
- `docs/kernel/README.md`
  - feature 説明に `unikernel` の位置づけと `hosted` との排他、`start_kernel` の分岐内容を追記。

#### 7.2.1 入口の流れ（`unikernel` 有効時）

1. BSP のアーキテクチャ boot adapter（Limine 等）が `BootInfo` を作り、`start_kernel(&BootInfo)` を呼ぶ。
2. `start_kernel` は earlyfb 設定、boot CPU 情報の報告、`register_boot_cpu`（ID 記録）、起動ログの後、`prepare_bare_metal_memory(boot_info)` を実行する。ここまで通常構成と共通。
3. `#[cfg(feature = "unikernel")]` 分岐で `unikernel::unikernel_entry(boot_info, heap_paddr)` を呼ぶ。
4. `unikernel_entry` が `UnikernelContext` を `Once` に設定し、`[unikernel]` メッセージを early console に出力し、リンクされた `scarlet_unikernel_main()` を直接呼ぶ。
5. アプリは `scarlet::unikernel` の API（および既存の `println!` 等）を通常の Rust 関数呼び出しとして使う。syscall/trap/scheduler/ELF ロードは通らない。

### 7.3 stub / drop したもの

今回の骨格はコンパイル単位の完全除外ではなく、**起動経路から外すこと**を基本としている。`network` / 任意 ABI / `hypervisor` は feature を切ればコンパイル対象から外れるが、`unikernel` 単独では既存モジュールはコンパイルされたままである（段階移行のため）。

| 対象 | 今回の扱い | 補足 |
| --- | --- | --- |
| scheduler / `Task` / `/init` 起動 | drop（実行しない） | `start_prepared_kernel` を呼ばない。init タスク、idle タスク、reaper、`start_scheduler`、AP 解放を行わない。 |
| process / executor / ELF ロード | drop（実行しない） | `TransparentExecutor::execute_binary("/init")` を呼ばない。 |
| VFS / initramfs / FS ドライバ | drop（実行しない） | `init_global_vfs_manager`、`init_initramfs`、deferred probe 再試行を呼ばない。 |
| syscall / ABI 登録 | drop（実行しない） | syscall 表、ABI initcall、ABI ディスパッチは使わない。コード自体は feature で切らない限りコンパイルされる。 |
| Shield | drop（実行しない） | 認証・ラベル判定の経路に入らない。コンパイル単位では残る。 |
| network | feature 無効推奨・実行しない | `--no-default-features ... unikernel` 構成では network モジュール・driver・syscall はコンパイル対象外。`NetworkManager::init` は呼ばない。 |
| device / ドライバ探索 / graphics / PCI | drop（実行しない） | `DeviceManager::populate_devices_from_source`、`GraphicsManager::discover_graphics_devices`、PCI scan を呼ばない。 |
| early/driver/late initcall | drop（実行しない） | `early_initcall_call`、`driver_initcall_call`、`call_initcalls` を呼ばない。UART driver 登録、GIC/PLIC、timer init 等も走らない。 |
| kernel VM (`kernel_vm_init`) / LSM symbol table | drop（実行しない） | boot ページテーブルと direct map のみ使う。`lsm::symbol::init_kernel_symbols()` を呼ばない。 |
| timer 割り込み / `KernelTimer` | drop（実行しない） | `get_kernel_timer().init()` を呼ばない。monotonic 読み出しだけ arch カウンタを直接使う。タイマー割り込み・sleep/wake は未実装。 |
| hypervisor | feature 無効推奨・実行しない | `init_hv` / `init_hv_per_cpu` を呼ばない。 |
| 通常コンソール (TTY) | 未使用 | `enable_normal_console()` を呼ばないため、`println!`/API は early console（AArch64 は FDT 選択 UART/framebuffer fallback、RISC-V は SBI debug console）へ出る。 |

### 7.4 ビルド・テスト確認コマンドと結果

環境: `/home/hatch/.cargo/bin` の `cargo`（第2・第3段階と同じ nightly）。すべて `kernel` ディレクトリで実行し、`--locked` を付けた。`cargo check` のみで、実リンク・QEMU 起動は行っていない。

| 構成 | コマンド（`cargo check --locked` に続くもの） | 結果 |
| --- | --- | --- |
| 通常 riscv64 lib | なし | 成功、エラー 0 |
| 通常 riscv64 tests | `--tests` | 成功、エラー 0 |
| 通常 aarch64 lib | `--target targets/aarch64-unknown-none-elf.json` | 成功、エラー 0 |
| 通常 aarch64 tests | `--target targets/aarch64-unknown-none-elf.json --tests` | 成功、エラー 0 |
| 通常 + `unikernel` riscv64 lib（参考） | `--features unikernel` | 成功、エラー 0 |
| 通常 + `unikernel` aarch64 lib（参考） | `--target targets/aarch64-unknown-none-elf.json --features unikernel` | 成功、エラー 0 |
| unikernel 構成 riscv64 lib | `--no-default-features --features "user-fpu,user-vector,limine,unikernel"` | 成功、エラー 0（警告 324。既存の未使用 import 等） |
| unikernel 構成 riscv64 tests | 上記 + `--tests` | 成功、エラー 0 |
| unikernel 構成 aarch64 lib | `--target targets/aarch64-unknown-none-elf.json --no-default-features --features "user-fpu,user-vector,limine,unikernel"` | 成功、エラー 0（警告 259） |
| unikernel 構成 aarch64 tests | 上記 + `--tests` | 成功、エラー 0 |

補足:

- `git diff --check`: 成功（空白エラーなし）。
- `cargo fmt -- --check` は rustfmt が環境に無く未実施（第2・第3段階と同じ）。手動で既存の整形に合わせている。
- `hosted` + `unikernel` の `compile_error!` はコード上追加したが、`hosted` ターゲットのビルド確認は今回行っていない（既存環境の確認範囲外）。
- `cargo check` はリンクを行わないため、BSP が `scarlet_unikernel_main` を提供しない場合の未定義シンボルはこの確認では検出されない。実リンク時のエントリ解決とイメージ生成は未確認。

### 7.5 通常ビルドを壊していないか

- `kernel` の default 構成は riscv64 lib/tests と aarch64 lib/tests の 4 構成で `cargo check --locked` が成功し、エラー 0。
- 通常構成の `start_kernel` の処理順・処理内容は変えていない。差分は `#[cfg(not(feature = "unikernel"))]` ブロックへの囲みと、`start_kernel` 上の `#[cfg(feature = "unikernel")]` 分岐追加のみ。
- 追加した `read_time_ns()` は既存 API を変更しない追加関数。`hosted/timer.rs` は `hosted` 時のみコンパイルされる追加関数。
- `docs/kernel/README.md` の記述更新のみで、既存プロジェクトの `scarlet.toml` や Makefile の feature は変更していない（`unikernel` は default 外なので通常プロファイルに影響しない）。
- 未確認範囲: BSP 実リンク、QEMU 実行、`cargo scarlet build`、`hosted` ビルド、外部利用者の `default-features = false` 構成（第2・第3段階と同じ）。

### 7.6 計測（イメージサイズ・起動時間）

今回は未実施。理由: この環境に `cargo-scarlet` と `nix` が無く、BSP を含むリンク済み ELF / Limine イメージを生成できない。`cargo rustc --emit=obj` によるオブジェクト確認は前段で約 6 分を要したため、今回の骨格確認では `cargo check` に絞った。

実施する場合の手順（第1段階レポート 5.3 の案を今回の構成に合わせたもの）:

1. 同じ BSP・同じツールチェーン・同じ profile（release 固定、strip 有無を明記）で、default 構成と `--no-default-features --features "user-fpu,user-vector,limine,unikernel"` 構成をリンクする。
2. カーネル ELF に `readelf -S` / `size -A` を実行し、`.text`, `.rodata`, `.data`, `.initcall.early`, `.initcall.driver`, `.initcall.late`, `.trampoline`, `.scarlet_ksyms`, `.bss` を比較する。`nm -C --defined-only` で `network::` / `abi::linux` 等のシンボル残存と initcall 登録数を確認する（`#[used]` のため）。
3. 起動時間はゲスト内で AArch64 `cntvct_el0`/`cntfrq_el0`（`arch::timer::read_time_ns()`）または RISC-V `rdtime`/FDT timebase を使い、`limine_entry` 冒頭・`prepare_bare_metal_memory` 完了時・`unikernel_entry` 入口・`scarlet_unikernel_main` 入口の差分を記録する。ホスト側は QEMU 起動から既知のシリアルマーカーまでの壁時計を同一条件（QEMU 版、machine、TCG/KVM、CPU 数、RAM、コールド/ウォーム）で複数回測り、中央値と最小/最大を出す。
4. 実行時メモリは PMM 使用量、固定ヒープ 512 MiB 予約（`environment/layout64.rs` の `KERNEL_HEAP_SIZE`）とピーク使用量、静的 `.bss` を記録する。

### 7.7 残課題と次の一手

1. **BSP / 最小アプリの実体追加（優先度: 高）**
   - 現在は kernel crate 内の入口と API 骨格のみ。`projects/aarch64-limine-unikernel` 等の BSP と、`scarlet_unikernel_main` を定義する `no_std` アプリ（例: early console に1行出して `halt_forever()` するだけ）を追加し、`cargo scarlet build` と QEMU で起動到達を確認する。
   - リンク時に `scarlet_unikernel_main` の未定義エラーにならないか、リンカスクリプト（`.init` / `.limine_requests` / アプリセクション）と BSP の `KERNEL_STACK` で足りるかを確認する。
2. **AP の扱い**
   - Limine adapter は `start_kernel` 前に `bootstrap_aps()` を呼び、AP を `wait_for_ap_release` で待機させる。unikernel 経路は `start_secondary_cpus` を呼ばないので AP は解放されない（単一 CPU 前提としては安全側）。ただし起動時間・リソース上、unikernel では `bootstrap_aps()` 自体を呼ばない分岐にするか検討する。
3. **割り込み・タイマー待機 API**
   - 現在の timer API は monotonic 読み出しと busy-wait のみ。ブロッキング sleep、タイマー割り込み、割り込みコントローラ（GIC/PLIC/CLINT/SBI timer）の最小直接初期化は未実装。必要なら device framework/initcall を経由しない最小初期化関数を arch 側に切り出す。
4. **コンパイル単位の除外（feature 化）**
   - `unikernel` 有効時も、`network`/ABI/hypervisor を切らない限りそれらのモジュールはコンパイルされる。`unikernel` を選択したら `task`/`sched`/`syscall`/`fs`/`abi`/`shield`/`device`/`drivers` をコンパイルから外すには、前段の crate 分割または feature ゲート作業が必要。特に `fs` ↔ `shield` ↔ `task`、`task` ↔ `sched`、`object` 中央 enum の依存解消が前提になる。
5. **initcall とグローバル初期化**
   - 現在の unikernel は initcall を一切呼ばないため、driver 登録に依存する機能は使えない。必要なドライバだけを明示的に呼ぶ初期化リスト（例: `unikernel::init_console()` / `init_timer()`）を追加する方向が現実的。
6. **ヒープサイズ**
   - `prepare_bare_metal_memory` は 512 MiB の固定ヒープを確保する（`KERNEL_HEAP_SIZE`）。unikernel の RAM 要件を下げるには、feature/設定でヒープサイズを可変にする必要がある。今回の骨格では変更していない。
7. **計測と CI**
   - 上記 7.6 の計測を Nix / `cargo-scarlet` 環境で実施する。
   - CI には少なくとも default 4 構成と unikernel 4 構成（riscv64/aarch64 × lib/tests）の `cargo check --locked` を追加し、可能なら unikernel 構成の BSP 実リンクとシンボル残存チェックを追加する。

### 7.8 判断待ち

- **アプリの記述形態（専用ランタイム crate の要否）**: 今回は `no_std` Rust のアプリ/BSP が kernel crate（`scarlet::unikernel` と既存 API）を直接使う形の骨格にした。`scarlet_std` 相当の新しい unikernel ランタイム crate（ファイル/ネット/alloc/ログ等の薄い facade）を新設するか、アプリは kernel crate を直接使うままにするかは未決。新設する場合は既存 `user/lib/std` の syscall ベース実装とは別 crate になる。
- **アプリ入口シンボルの契約**: 現在は `#[unsafe(no_mangle)] pub extern "C" fn scarlet_unikernel_main() -> !` をリンカシンボルとして要求する。Rust の型付き `AppEntry` を BSP から登録する方式（`#[used]` static や linker section）、または `#[unsafe(no_mangle)]` の固定シンボル名のどちらを正式契約にするかは未決。前者は複数アプリ選択やテストがしやすいが、リンク仕組みの追加が必要。
- **`unikernel` と他 feature の排他範囲**: `hosted` は `compile_error!` にした。`network`/`abi-*`/`hypervisor` は実行経路から外すだけでコンパイルは許している（default + `unikernel` もチェック成功させた）。これらを `unikernel` 指定時に `compile_error!` で禁止するか、feature 依存で自動的に落とす（例: `unikernel = []` のままにせず排他を強制する）かは未決。段階移行中は現状の「コンパイルは許す・実行しない」が扱いやすいと判断した。
- **timer API の形**: 現在は `arch::timer::read_time_ns()` による直接読み出しと busy-wait。将来 `timer` crate 相当のソフトウェアタイマー/待機キューを残す場合、`KernelTimer`/`InterruptManager` を初期化するのか、unikernel 専用の単純な割り込みなし/割り込みあり実装を分けるのかは未決。
- **AP 起動の分岐位置**: unikernel 時に Limine adapter の `bootstrap_aps()` を呼ぶかどうか（現状は呼ばれて待機するだけ）。単一 CPU 前提を明示して呼ばないようにするか、将来 SMP unikernel を許すかは未決。
- **ヒープ固定 512 MiB の扱い**: `KERNEL_HEAP_SIZE` を feature/定数/動的サイズに変更するかは、BSP とリンカスクリプト、PMM の前提（物理連続確保）を含めて決める必要がある。
- **既存 `start_kernel` 共有範囲**: 現在は `kernel_vm_init` を unikernel で呼ばない（boot ページテーブルと direct map のみ）。`kernel_vm_init` は `mmio`/`ioremap` 等のため `KERNEL_AREA`/`KERNEL_HEAP_AREA` メタデータを必要とする箇所があり、将来 driver を使う場合は呼び出しが必要になる可能性がある。どこまでを「メモリ準備」に含めるかは未決。

## 8. 第5段階: Linux互換ABIの直接リンク・直接呼び出し

対象: 同じ worktree（`work/unikernel-review`）。第2〜4段階の未コミット diff を残したまま、その上に積んだ。コミット・push はしていない。詳細な調査・設計・測定・検証・未対応一覧は新規 `UNIKERNEL_STD.md` に記録した。ここでは要点のみ記す。

### 8.1 実装概要

- **主対象**: Linux互換ABI。`user/lib/std`（scarlet-std）は legacy no_std facade として対象外、Scarlet Native は比較スライスに留めた（2026-12-16 の前提訂正に従う）。
- `kernel/src/abi/linux/generic/direct.rs`（新規、`unikernel` + `abi-linux` 時のみ）:
  - 単一の leaked `Task` と `LinuxAbi`、early console の fd 0/1/2、`direct_kernel_buffers` を初期化。
  - syscall ごとの型付き直接入口（`read`, `write`, `clock_gettime`, `exit`, `exit_group`）、const generic の `syscall_const::<NUMBER>`、C ABI シンボル（`scarlet_unikernel_linux_read/write/clock_gettime/exit/exit_group/syscall`）、実行時番号 fallback を提供。
  - 未対応 syscall は `-ENOSYS` を返す。`exit`/`exit_group` はハンドラコアを呼んだ後、ステータスを記録して `halt_forever()` する。
  - ルート事実: 直接入口は syscall 番号の dispatch 表を引かず、`fs::write_args` 等の具体コアへ直接リロケーションする（riscv64 オブジェクトのリロケーションで確認）。`syscall_const` は const match が monomorphize 時に畳み込まれる形である。
- `kernel/src/abi/linux/generic/{fs,time,proc}.rs`:
  - `read_args` / `write_args` / `clock_gettime_args` / `request_exit[_group]` の Trapframe 非依存コアを抽出し、既存トラップハンドラは `Some(trapframe)` を渡して従来どおり委譲する。直接入口は `waiting_frame=None` で呼び、待機が必要な場合は `EAGAIN`/`ENOSYS` を返す。
- `kernel/src/task/mod.rs`, `library/std/usercopy.rs`, `earlycon.rs`, `time.rs`, `unikernel.rs`:
  - `UNIKERNEL_CURRENT_TASK` / `unikernel_task()` と `direct_kernel_buffers` を追加。直接入口は scheduler の per-CPU `current_task` 探索を経由せず静的タスクを引く。
  - 直接コールのバッファは shared kernel address として `copy_from_user`/`copy_to_user` と `read_stream_to_user` で直接コピーする。
  - `unikernel::linux` API と C ABI re-export を追加。`user/lib/std` は変更していない。

### 8.2 最適化の確認（要点）

- 直接入口の呼び出し関係に dispatch 表・syscall 番号の実行時 match は現れない（`scarlet_unikernel_linux_write` 200 B -> `fs::write_args` への直接 reloc、`read`/`clock_gettime` も同様）。一方、既存のトラップ経路と initcall 登録（riscv64 unikernel+abi-linux オブジェクトで `.initcall.*` 入力セクション 37 個）は残り、`dispatch_standard_common_syscall` もオブジェクト内に併存する。
- 残る最適化阻害: `StreamOps`/`Selectable` の dyn trait 呼び出し、ハンドラコアの LTO なしでは跨 crate インライン化されない点、`STATE` の Once/IrqSpinLock、`mytask()`/`unikernel_task()` のチェック、`#[used]` initcall と ABI 登録、`KernelObject` 中央 enum / `Arc<dyn ...>`。
- 推奨ビルド設定は BSP の `[profile.release]` に `lto = "fat"`, `codegen-units = 1`, `panic = "abort"` を置き、アプリと kernel を同一 Cargo グラフの path 依存（rlib）としてビルドすること。C shim は LTO するか、C ABI 直接シンボルを呼ぶ。`unikernel` 時の initcall 登録除外は未実装（残課題）。

### 8.3 検証と残課題

- 検証コマンド・結果は `UNIKERNEL_STD.md` 7章に記録。riscv64/aarch64 の unikernel+abi-linux、通常 default の `cargo check`、`--tests`、`git diff --check` を実施（詳細は同書）。QEMU 実行と `cargo-scarlet`/`nix` による正規イメージビルドは環境に無いため未実施。
- 残課題: 実 BSP/最小アプリの追加と QEMU 起動確認、アプリ側最小 shim の配置、`unikernel` 時の initcall/ABI 登録のコンパイル除外、対応 syscall 拡張、libc 改変境界の判断、実リンク後の `.text`/到達シンボル測定、過去の 2026-12-13 測定条件の再現。

## 9. 第6段階（追撃フェーズ2）: initcall除外、マクロ生成、関数ごとshimとDCE

対象: 同じ worktree（`work/unikernel-review`）。第5段階の未コミット diff の上に積んだ。詳細・測定条件・数値・未対応/判断待ちは `UNIKERNEL_STD.md` 第9章を参照。ここでは要点のみ記す。

- **initcall登録の除外**: `kernel/src/initcall/{early,driver,late}.rs` の `#[used] static` を `#[cfg(not(feature = "unikernel"))]` にし、37件のinitcall登録をunikernel構成で0件にした。起動に必要な初期化は既存の明示呼び出し（`prepare_bare_metal_memory` と `direct::init`）のみで、initcallに残すものはない。
- **残存ルートの対処**: initcall除外後も約1.93MB残ったため、リンクマップから `trap_init` -> `arch_exception_handler` -> `syscall_dispatcher` と `Task::new` の `ScarletAbi` trait object vtable が主因と特定した。`arch/{riscv,aarch64}/trap/exception.rs` のトラップsyscallアームを `#[cfg(not(feature = "unikernel"))]` にし、`Task::new_with_namespace` の `default_abi` をunikernelでは `None` にした（通常構成のトラップ経路は不変）。さらに boot/trap例外ハンドラとTaskのVM管理等は残る。
- **マクロ一括生成**: `kernel/src/abi/linux/generic/macros.rs` の `syscall_table!` に `; direct { ... }` 節を追加し、既存の1つの定義表（`generic/mod.rs`）からトラップ表・`Syscall` enum・型付きRust入口・Cシンボル `scarlet_unikernel_linux_*`・const generic `syscall_const`・実行時番号fallbackのmatchアームを生成する。`direct.rs` の手書き型付き入口はマクロ生成のre-exportに置換した。Unikraftの `UK_SYSCALL_DEFINE` / syscall shim 表（出典: <https://unikraft.org/docs/internals/syscall-shim>、<https://unikraft.org/blog/2022-12-02-unikraft-releases-janus>）の考え方を適用し、musl内部置換や `Makefile.uk` 生成は外部ツールチェーン境界として未採用と明記した。
- **関数ごとshim**: 新規 `user/lib/scarlet-unikernel-shim`（no_std、依存なし）が `write`/`read`/`clock_gettime`/`_exit`/`exit`/`exit_group` を `scarlet_unikernel_linux_*` へ直接結線する。単一 `__syscall` フォールバックと既存動的libcの境界を明記した。番号fallback（Linux `scarlet_unikernel_linux_syscall`、Native `scarlet_unikernel_syscall[_u64]`）は未改変スタブ/レガシーfacade用であり、本命は型付き入口+関数ごとshimであるとdocコメントと資料に明記した。
- **実リンク測定（riscv64、probe BSP、`--gc-sections`、opt-level=3、debug=0）**: 同一probeでのinitcall除外前後は `.text` 3,867,684 B -> 702,176 B（-81.8%、initcall登録37 -> 0）。default構成（全feature、通常boot経路）は4,986,858 Bで、unikernel typed比 +4,284,682 B。typed構成では `fs::read_args`、`time::clock_gettime_args`、`scarlet_unikernel_linux_syscall`、`dispatch_standard_common_syscall`、`register_linux_abi` が消え、残る直接ハンドラは `fs::write_args` と `direct::exit_with_group` のみ。fallback構成は `scarlet_unikernel_linux_syscall` 内に実行時番号matchと全5直接ハンドラへの到達が残る（逆アセンブルで確認）。
- **dev/release相当の比較とKERNEL_STACK（詳細は `UNIKERNEL_STD.md` 9.4.3）**: 9.4と同じprobeで、`[profile.dev] debug-assertions = false`（または `CARGO_PROFILE_DEV_DEBUG_ASSERTIONS=false`）により依存クレート全体と `build-std` の `debug_assertions` だけを無効化したrelease相当を実リンクした（条件は9.4と同一、コード変更なし）。typedは dev / release相当で `.text` 702,176 / 519,902 B、`.rodata` 146,368 / 76,360 B、`.data` 8,398,528 / 6,888 B、`.bss` 682,240 / 9,072,640 B、ELF 10,684,560 / 1,381,616 B。fallbackは `.text` 712,194 / 531,566 B、`.rodata` 147,176 / 78,040 B、`.data` 8,398,528 / 7,016 B、`.bss` 682,240 / 9,072,640 B、ELF 10,704,256 / 1,411,400 B。`KERNEL_STACK`（`0x800000` B）は `kernel/src/mem/mod.rs:50-61` のパターンにより devでは型 `D`（`.data`、`0xdeadbeef` 初期化）、release相当では型 `B`（`.bss`、ゼロ初期化）へ移る。devの `.data` 約8 MiBはイメージ実体ではなくデバッグ用スタック初期化パターンであり、実行時メモリは `.bss` を含めて両構成とも8 MiB規模が残る。イメージサイズと実行時メモリを混同しないよう9.4.3に明記した。
- **検証**: 通常/unikernel+abi-linux/unikernelのみ × riscv64/aarch64 × lib/tests の `cargo check --locked` がすべて成功、`user/lib/scarlet-unikernel-shim` のhost `cargo check --offline` 成功、probe実リンク成功、`git diff --check` 成功。rustfmtは環境に無く未実行。追加のrelease相当測定も `stat`/`size -A`/`nm -S`/`readelf` で実施し、コード変更はない。

## 10. 第7段階（追撃フェーズ3）: 合成Trapframe、musl静的hello到達点、ドライバ選択骨格

対象: 同じ worktree（`work/unikernel-review`）。第9章の未コミット diff の上に積んだ。詳細・監査・測定条件・数値・未対応/判断待ちは `UNIKERNEL_STD.md` 第10章を参照。コミット・pushはしていない。

- **背景の訂正**: ScarletのLinux互換ABIではDebian userspace（glibc）が既に動作し、syscallハンドラのカバレッジは証明済みである。muslを選ぶ理由はカバレッジではなく、静的muslのsyscall継ぎ目（`src/internal/syscall.h`、`syscall_arch.h` の `__syscall0..6`）をソースレベルで直接呼び出しへ差し替えやすいことである。Unikraftのsyscall-shim方式（<https://unikraft.org/docs/internals/syscall-shim>）を参考に、リンク時のシンボル差し替えではなくmuslソース側の置換を採用方針とした。
- **合成Trapframe方式**: 全syscallのTrapframe非依存コア抽出はやめ、既存の高速5件（`read`/`write`/`clock_gettime`/`exit`/`exit_group`）を残し、58件をスタック上の `Trapframe` に番号と引数を詰めて既存の具体ハンドラを直接呼ぶ `invoke_synthetic` 経由にした。`syscall_table!` の `; synthetic { ... }` 節から型付きRust入口・Cシンボル `scarlet_unikernel_linux_*`・const generic・番号fallbackを生成し、dispatch表は経由しない。トラップ表185件のうち63件が直接入口を持ち、残り122件は未生成（`-ENOSYS`、C/Rustシンボル無し）。
- **副作用の無効化と未対応**: RISC-Vの `increment_pc_next` は `uses_direct_kernel_buffers()` で早期return（AArch64は元々no-op）。合成ハンドラ本体は戻り先PC・戻り値レジスタ・TLS・フレーム保存を変更しない。待機が必要な `read`/`write`/`writev`/`readv` は direct 経路で `EAGAIN`/`ENOSYS` を返しスケジューラへ合成フレームを渡さない（direct buffer の `sys_vectored_io` はVMA事前検証も省略）。clone/fork/execve/wait、futex、シグナル配送/sigreturn、ブロッキング待機、ソケット、VFS列挙/変更などは理由付きで未対応一覧にした。
- **musl静的helloの到達点**: 環境にmuslソース・クロスツールチェーン・QEMUが無いため、musl実物ではなく、同じ起動syscall列と `printf`（`writev`）/`malloc`（`mmap`）を持つフリースタンディングC `user/lib/scarlet-unikernel-shim/c/{minicrt.c,hello.c}` をRISC-Vへクロスコンパイルし、`c-hello` probeとして実リンクした。muslの `_start`/CRT/auxv/スタック/TLSと `openat` 等は未対応・未検証。入手方法（`musl-tools`、musl.cc、musl.libc.orgのソース、ライセンス）は資料に記載し、外部バイナリは取り込んでいない。
- **ドライバ選択骨格と棚卸し**: 新規 `kernel/src/unikernel_drivers.rs` に `DriverInit { name, init }` とターゲット別 `SELECTED_DRIVERS`（現状は空）と直接呼び出しの `init_selected()` を置き、`unikernel_entry` から呼ぶ。`#[used]` initcallには戻さず、リンクELFにドライバ登録シンボル・`.initcall` が無いことを確認した。`driver_initcall!` は有効36箇所（+コメント2）、`early_initcall!` 8箇所、`late_initcall!` 10箇所。early console（RISC-V SBI、AArch64 earlycon/earlyfb）でhelloは足り、FDT/PCIe列挙かBSP静的記述かの選択肢と依存を一覧化した。
- **サイズ（riscv64、target `riscv64gc-unknown-none-elf.json`、opt-level=3/debug=0、LTOなし、`--gc-sections`、devと`debug-assertions=false`のrelease相当）**: release相当ではtyped `.text` 515,352 B（`.rodata` 76,064 / `.data` 7,016 / `.bss` 9,072,640 / ELF 1,396,200）、fallback `.text` 746,474 B（102,544 / 7,024 / 9,072,640 / 1,933,696）、`c-hello`（`minicrt.c`+`hello.c`）`.text` 579,558 B（86,944 / 7,016 / 9,072,640 / 1,567,432）。devではtyped 692,024 B、fallback 975,518 B、c-hello 765,292 Bで、devの `.data` 8,399,504 Bは `KERNEL_STACK` 8,388,608 B（`0x800000`）のデバッグ初期化パターンを含む。release相当では `KERNEL_STACK` は `.bss` へ移り、8MiBは実行時メモリに残る。詳細は `UNIKERNEL_STD.md` 10.5。
- **検証**: 通常/unikernel+abi-linux/unikernelのみ × riscv64/aarch64 × lib/tests の12構成の `cargo check --locked` がすべて成功、`user/lib/scarlet-unikernel-shim` のhost `cargo check --offline` 成功、probe/c-hello実リンク成功、`git diff --check` 成功。rustfmtは環境に無く未実行。
