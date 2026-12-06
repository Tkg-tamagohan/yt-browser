//! 段階的 i18n 基盤（`ja` / `en` 辞書 + `{name}` プレースホルダ置換 + `ui.language` 連動）。
//!
//! Phase 4-2 ではシェルと共通 UI 用のキーのみを定義し、画面固有キーは Phase 4-3〜4-8 で段階移植する。

/// DB 設定キー（Svelte 版 `ui-prefs.ts` と完全互換）。
pub const SETTING_UI_LANGUAGE: &str = "ui.language";

/// サポートする UI 言語。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    Ja,
    En,
}

impl Language {
    pub fn from_setting(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("en") => Self::En,
            _ => Self::Ja,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ja => "ja",
            Self::En => "en",
        }
    }
}

/// 静的辞書からキーに対応する文言を取得する。未定義キーはキー文字列をそのまま返す。
pub fn t(lang: Language, key: &str) -> &str {
    let table = match lang {
        Language::Ja => JA_MESSAGES,
        Language::En => EN_MESSAGES,
    };
    for &(k, v) in table {
        if k == key {
            return v;
        }
    }
    // 未定義時は ja フォールバックを試す
    if lang != Language::Ja {
        for &(k, v) in JA_MESSAGES {
            if k == key {
                return v;
            }
        }
    }
    key
}

/// `{name}` 形式のプレースホルダを置換した文言を返す。
/// 未定義キーの場合はキー文字列自体をテンプレートとして扱う。
pub fn t_fmt(lang: Language, key: &str, args: &[(&str, &str)]) -> String {
    let template = t(lang, key);
    format_placeholders(template, args)
}

/// テンプレート中の `{name}` を `args` の対応値へ置換する。
pub fn format_placeholders(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('}') {
            let name = &after_open[..close];
            if let Some(&(_, value)) = args.iter().find(|&&(k, _)| k == name) {
                out.push_str(value);
            } else {
                out.push('{');
                out.push_str(name);
                out.push('}');
            }
            rest = &after_open[close + 1..];
        } else {
            out.push_str(&rest[open..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

const JA_MESSAGES: &[(&str, &str)] = &[
    ("app.title", "yt-browser (GPUI)"),
    ("app.subtitle", "Phase 4-2 ネイティブシェル・共通 UI 基盤"),
    ("nav.shell", "シェル"),
    ("nav.components", "UI 部品"),
    ("nav.virtual_list", "仮想リスト"),
    ("nav.image_cache", "画像キャッシュ"),
    ("nav.os_bridge", "OS 連携"),
    ("settings.ui.theme", "配色テーマ"),
    ("settings.ui.theme.dark", "ダーク"),
    ("settings.ui.theme.light", "ライト"),
    ("settings.ui.theme.system", "システムに合わせる"),
    ("settings.ui.density", "表示密度"),
    ("settings.ui.density.comfortable", "標準"),
    ("settings.ui.density.compact", "コンパクト"),
    ("settings.ui.language", "UI 言語"),
    ("settings.ui.language.ja", "日本語"),
    ("settings.ui.language.en", "English"),
    ("common.close", "閉じる"),
    ("common.cancel", "キャンセル"),
    ("common.confirm", "確定"),
    ("common.open", "開く"),
    ("common.enabled", "有効"),
    ("common.disabled", "無効"),
    ("shell.status.data_dir", "データ保存先: {path}"),
    ("shell.status.mode.isolated", "隔離ベンチモード（IPC・レジストリ抑止）"),
    ("shell.status.mode.custom", "開発分離モード（YB_DATA_DIR）"),
    ("shell.status.mode.default", "標準モード（Tauri 版互換パス）"),
    ("shell.status.db_ok", "SQLite 接続: 正常"),
    ("shell.status.deep_link", "最新 deep link: {url}"),
    ("shell.status.deep_link_none", "最新 deep link: 未受信"),
    ("shell.input.placeholder", "日本語 IME 入力・Enter 確定をテスト..."),
    ("shell.input.submitted", "確定テキスト: {text}"),
    ("shell.toggle.disable_input", "入力欄を無効化"),
    ("shell.modal.open", "モーダルを開く"),
    ("shell.modal.title", "モーダル確認（ESC で閉じる）"),
    ("shell.modal.body", "フォーカストラップと ESC キーによる閉鎖を確認できます。"),
    ("shell.toast.show", "トースト表示"),
    ("shell.toast.sample", "トースト通知 #{count}（× または自動消去）"),
    ("shell.vlist.summary", "全 {total} 件（表示密度: {density} / 可視範囲＋オーバースキャンのみ描画）"),
    ("shell.vlist.row", "行 #{index} — 仮想リスト項目（定数描画）"),
    ("shell.cache.summary", "キャッシュ: {items}/{max_items} 枚 ・ {bytes}/{max_bytes} B ・ エビクション: {evictions} 回"),
    ("shell.cache.load_demo", "デモ画像をキャッシュ投入 (+4 枚)"),
    ("shell.cache.clear", "キャッシュ全消去"),
    ("shell.os.copy_clip", "クリップボードへコピー"),
    ("shell.os.read_clip", "クリップボード読取"),
    ("shell.os.copied", "クリップボードへコピーしました"),
    ("shell.os.clip_value", "クリップボード内容: {text}"),
    ("shell.os.open_dialog", "ファイル選択ダイアログ"),
    ("shell.os.save_dialog", "保存先ダイアログ"),
    ("shell.os.dialog_result", "ダイアログ結果: {path}"),
    ("shell.os.notify", "デスクトップ通知テスト"),
    ("shell.os.notify_title", "yt-browser (GPUI)"),
    ("shell.os.notify_body", "Windows デスクトップ通知のテストです"),
    ("shell.os.open_data_dir", "データフォルダを開く"),
    ("shell.os.monitors", "接続モニター数: {count}"),
    // ---- Phase 4-3a ナビ 6 項目・準備中 ----
    ("nav.play", "再生"),
    ("nav.feed", "フィード"),
    ("nav.search", "検索"),
    ("nav.library", "ライブラリ"),
    ("nav.settings", "設定"),
    ("nav.queue", "キュー"),
    ("nav.comingSoon.title", "{name}（準備中）"),
    (
        "nav.comingSoon.body",
        "この画面は後続フェーズ（Phase 4-3b〜4-8）で順次移植予定です。",
    ),
    // ---- 初回セットアップウィザード・依存検出 ----
    ("setup.title", "初回セットアップ — 依存ツールの確認"),
    (
        "setup.desc",
        "yt-browser の再生とメタデータ取得には mpv・yt-dlp・deno を使用します。現在の検出状況を確認して開始してください。",
    ),
    ("setup.ok", "はじめる"),
    ("deps.loading", "依存ツールを確認中..."),
    ("deps.ok", "利用可能"),
    ("deps.missing", "未検出"),
    ("deps.recheck", "再確認"),
    // ---- 再生画面 `/` ----
    ("play.title", "URL / 動画 ID で再生"),
    (
        "play.input.placeholder",
        "YouTube URL または 11 文字の動画 ID を入力して Enter...",
    ),
    ("play.btn.play", "再生"),
    ("play.btn.resume", "続きから再生 ({position})"),
    ("play.btn.forceNormal", "通常窓で再生"),
    ("play.btn.forcePip", "PiP で再生"),
    ("play.resumeHint", "前回の続き: {position}（{title}）"),
    ("play.dbStatus", "SQLite スキーマ v{version}"),
    ("play.dbError", "DB エラー: {message}"),
    ("play.ytdlp.checking", "yt-dlp 確認中..."),
    ("play.ytdlp.found", "yt-dlp {version} ({path})"),
    ("play.ytdlp.missing", "yt-dlp 未検出"),
    ("play.ytdlp.update", "yt-dlp 更新"),
    ("play.ytdlp.updating", "更新中..."),
    ("ytdlp.updated", "yt-dlp を更新しました: {output}"),
    ("ytdlp.updateFailed", "yt-dlp の更新に失敗: {message}"),
    // ---- deep link ----
    ("deeplink.playing", "外部リンクから再生開始: {videoId}"),
    ("deeplink.imported", "プレイリスト「{name}」（{count} 件）を取り込みました"),
    ("deeplink.unsupported", "未対応の deep link URL です"),
    ("deeplink.failed", "deep link 処理に失敗: {message}"),
    ("deeplink.queueFailed", "キューへの追加に失敗: {message}"),
    // ---- 再生エラー 7 カテゴリ ----
    ("player.failed", "動画 {videoId} の再生に失敗しました"),
    ("player.failed.detailLine", "{base}（詳細: {detail}）"),
    ("player.failed.videoUnavailable", "動画を再生できません（{reason}）"),
    ("player.failed.reason.private", "非公開動画"),
    ("player.failed.reason.unavailable", "利用不可または削除済み"),
    ("player.failed.reason.membersOnly", "メンバー限定動画"),
    ("player.failed.reason.upcoming", "公開前のプレミア・待機枠"),
    ("player.failed.reason.other", "視聴制限または取得不可"),
    (
        "player.failed.cookieFailed",
        "ブラウザの Cookie 読み取りに失敗しました。設定を確認してください",
    ),
    (
        "player.failed.blocked",
        "YouTube 側で再生が制限されました。yt-dlp 更新や PO Token 設定を確認してください",
    ),
    (
        "player.failed.jsChallenge",
        "YouTube の JS チャレンジ解決に失敗しました。deno / yt-dlp の導入を確認してください",
    ),
    (
        "player.failed.noFormat",
        "指定画質のストリームが見つかりません。画質設定や yt-dlp を確認してください",
    ),
    (
        "player.failed.network",
        "ネットワークエラーで再生を開始できませんでした。接続を確認して再試行してください",
    ),
    ("player.failed.action.openDeps", "設定を開く"),
    ("player.failed.action.openLogs", "ログフォルダを開く"),
    // ---- プレイヤーカード本体 ----
    ("player.section.title", "再生中のプレイヤー"),
    ("player.empty", "現在再生中のプレイヤーはありません。URL または動画 ID から再生を開始してください。"),
    ("player.resumeApplied", "前回の位置（{position}）から再開しました"),
    ("player.error", "再生エラー: {message}"),
    ("player.restarted", "プレイヤー #{id} が異常終了したため再起動しました"),
    ("player.pause", "一時停止"),
    ("player.resume", "再開"),
    ("player.close", "終了"),
    ("player.volume", "音量"),
    ("player.speed", "速度"),
    ("player.frameBack", "1 コマ戻す"),
    ("player.frameForward", "1 コマ進める"),
    ("player.quality", "画質"),
    ("player.subtitle", "字幕"),
    ("player.subtitle.off", "なし"),
    ("player.subtitle.auto", "自動"),
    ("player.pip.on", "PiP 解除"),
    ("player.pip.off", "PiP"),
    ("player.focus", "前面化"),
    ("player.screenshot", "スクショ"),
    ("player.screenshot.saved", "スクリーンショットを保存しました: {name}"),
    ("player.screenshot.openFolder", "フォルダを開く"),
    ("player.copyLink", "リンクコピー"),
    ("player.copyLink.done", "タイトル付きリンクをコピーしました"),
    ("player.channel.subscribe", "購読"),
    ("player.channel.subscribed", "購読中"),
    ("player.channel.subscribing", "購読中..."),
    ("player.channel.subscribeDone", "チャンネル「{title}」を購読しました"),
    ("player.desc.open", "概要欄"),
    ("player.desc.close", "概要欄を閉じる"),
    ("player.desc.loading", "概要欄を読み込み中..."),
    ("player.desc.empty", "概要欄はありません。"),
    ("player.desc.failed", "概要欄の取得に失敗: {message}"),
    ("player.sponsor.skipped", "SponsorBlock: {category} をスキップしました"),
    ("player.sponsor.notify", "SponsorBlock: {category} 区間に入りました"),
    ("player.comingSoon.chat", "チャット（4-7）"),
    // ---- Phase 4-3c 共通動画行・関連動画・行アクション・ショートカット ----
    ("search.play", "再生"),
    ("search.block", "ブロック"),
    // ---- Phase 4-5 検索画面 /search ----
    ("search.title", "検索"),
    ("search.placeholder", "検索キーワード"),
    ("search.button", "検索"),
    ("search.searching", "検索中…"),
    ("search.empty", "結果がありません"),
    ("search.failed", "検索に失敗: {message}"),
    ("search.subscribe", "購読"),
    ("search.views.count", "{count} 回視聴"),
    ("search.views.man", "{count}万回"),
    ("search.views.oku", "{count}億回"),
    ("search.loadMore", "さらに読み込む"),
    ("related.title", "関連動画"),
    ("related.show", "関連動画を表示"),
    ("related.hide", "関連動画を閉じる"),
    ("related.loading", "読み込み中…"),
    ("related.empty", "関連動画が見つかりません"),
    ("related.failed", "関連動画の取得に失敗: {message}"),
    ("blocked.added", "{title} をブロックしました"),
    ("blocked.addFailed", "ブロックに失敗: {message}"),
    ("library.favorite.add", "お気に入りに追加"),
    ("library.favorite.remove", "お気に入りを解除"),
    ("library.favorite.added", "お気に入りに追加しました"),
    ("library.favorite.removed", "お気に入りを解除しました"),
    ("library.favorite.failed", "お気に入り操作に失敗: {message}"),
    ("library.undo", "元に戻す"),
    ("library.restored", "元に戻しました"),
    ("library.restoreFailed", "復元に失敗: {message}"),
    ("library.watchLater.add", "あとで見る"),
    ("library.watchLater.remove", "あとで見るを解除"),
    ("library.watchLater.added", "あとで見るに登録しました"),
    ("library.watchLater.removed", "あとで見るを解除しました"),
    ("library.watchLater.failed", "あとで見る操作に失敗: {message}"),
    ("library.playlist.addTo", "プレイリストに追加"),
    ("library.playlist.none", "プレイリストがありません"),
    ("library.playlist.createAdd", "作成して追加"),
    ("library.playlist.createFailed", "プレイリストの作成に失敗: {message}"),
    // ---- Phase 4-3b ループ・A-B・キュー・ブックマーク・ライブ待機 ----
    ("player.loop.none", "ループ: なし"),
    ("player.loop.all", "ループ: 全体"),
    ("player.loop.one", "ループ: 1 項目"),
    ("player.ab.off", "A-B: なし"),
    ("player.ab.a", "A-B: A 点"),
    ("player.ab.loop", "A-B: ループ中"),
    ("queue.tab.temp", "一時キュー"),
    ("queue.add", "キューに追加"),
    ("queue.playNext", "次に再生"),
    ("queue.added", "キューに追加しました"),
    ("queue.addedNext", "次に再生に追加しました"),
    ("queue.show", "キュー"),
    ("queue.panel.title", "キュー"),
    ("queue.play", "再生"),
    ("queue.clear", "全消去"),
    ("queue.shuffle", "残りをシャッフル"),
    ("queue.saveAsPlaylist", "プレイリストとして保存"),
    ("queue.savedAsPlaylist", "プレイリスト「{name}」に保存しました"),
    ("queue.saveAsPlaylistFailed", "プレイリストの保存に失敗: {message}"),
    ("queue.empty", "キューは空です"),
    ("queue.startFailed", "キューの再生開始に失敗: {message}"),
    ("queue.persistFailed", "キューの保存に失敗しました: {message}"),
    ("queue.restoreFailed", "キューの復元に失敗しました: {message}"),
    ("queue.remove", "削除"),
    ("queue.playingBadge", "再生中"),
    ("queue.limitExceeded", "キューの項目数が上限（{max} 件）に達しています"),
    ("library.playlist.added", "「{name}」に追加しました"),
    ("library.playlist.addFailed", "プレイリストへの追加に失敗: {message}"),
    ("library.playlist.newPlaceholder", "プレイリスト名"),
    ("library.playlist.create", "作成"),
    ("library.playlist.moveUp", "上へ"),
    ("library.playlist.moveDown", "下へ"),
    ("library.playlist.queueStop", "連続再生を止める"),
    ("bookmark.add", "ブックマーク"),
    ("bookmark.tab", "ブックマーク"),
    ("bookmark.empty", "ブックマークはありません"),
    ("bookmark.saved", "ブックマークを保存しました: {position}"),
    ("bookmark.duplicate", "この位置はすでに保存されています: {position}"),
    ("bookmark.addFailed", "ブックマークの保存に失敗: {message}"),
    ("bookmark.removed", "ブックマークを削除しました"),
    ("bookmark.removeFailed", "ブックマークの削除に失敗: {message}"),
    ("bookmark.remove", "削除"),
    ("bookmark.listFailed", "ブックマーク一覧の取得に失敗: {message}"),
    ("bookmark.play", "この位置から再生"),
    ("bookmark.playFailed", "ブックマーク位置からの再生に失敗: {message}"),
    ("bookmark.edit", "編集"),
    ("bookmark.labelSave", "保存"),
    ("bookmark.labelSaved", "ラベルを更新しました"),
    ("bookmark.labelFailed", "ラベルの更新に失敗: {message}"),
    ("bookmark.labelPlaceholder", "ラベル（空欄で位置表記へ復帰）"),
    ("livewait.add", "配信を待機"),
    ("livewait.waiting", "待機中"),
    ("livewait.remove", "待機を解除"),
    ("livewait.added", "配信を待機します: {title}"),
    ("livewait.duplicate", "この動画は既に待機中です"),
    ("livewait.live", "すでに放送中のため待機登録しません"),
    ("livewait.playNow", "再生する"),
    ("livewait.ended", "終了済みのため待機登録しません"),
    ("livewait.notBroadcast", "放送予定ではないため待機登録しません"),
    ("livewait.addFailed", "配信待機の登録に失敗: {message}"),
    ("livewait.removed", "待機を解除しました"),
    ("livewait.removeFailed", "待機の解除に失敗: {message}"),
    ("livewait.listFailed", "待機一覧の取得に失敗: {message}"),
    ("livewait.tab", "待機"),
    ("livewait.empty", "待機中の配信はありません"),
    ("livewait.scheduledUnknown", "開始予定 不明"),
    ("livewait.status", "ライブ待機: {message}"),
    // ---- PiP 一括整列 ----
    ("player.pipTile", "PiP を整列"),
    ("player.pipTile.count", "PiP 窓: {count} 台"),
    ("player.pipTile.done", "{count} 台の PiP 窓を整列しました"),
    ("player.pipTile.partial", "{ok}/{total} 台を整列しました（失敗: {message}）"),
    ("player.pipTile.failed", "PiP 窓の整列に失敗: {message}"),
    ("player.pipTile.noMonitor", "整列先のモニターが見つかりません"),
    // ---- 画質プリセット ----
    ("settings.quality.preset.1080", "1080p 以下（標準）"),
    ("settings.quality.preset.1080p60", "1080p 60fps 優先"),
    ("settings.quality.preset.av1", "1080p AV1 優先"),
    ("settings.quality.preset.best", "最高画質（制限なし）"),
    // ---- 購読フィード画面 `/feed` (Phase 4-4) ----
    ("feed.title", "購読フィード"),
    ("feed.subscribe.title", "チャンネルを購読"),
    ("feed.subscribe.placeholder", "チャンネル ID (UC...) / URL / @handle"),
    ("feed.subscribe.button", "購読"),
    ("feed.subscribed", "{title} を購読しました"),
    ("feed.subscribeFailed", "購読に失敗: {message}"),
    ("feed.unsubscribed", "{title} の購読を解除しました"),
    ("feed.unsubscribe", "解除"),
    ("feed.failed", "操作に失敗: {message}"),
    ("feed.category.label", "カテゴリ"),
    ("feed.category.none", "未分類"),
    ("feed.category.placeholder", "カテゴリ名"),
    ("feed.category.add", "カテゴリ追加"),
    ("feed.categoryAdded", "カテゴリ「{name}」を追加しました"),
    ("feed.channels.title", "購読チャンネル"),
    ("feed.channels.filter", "表示するカテゴリ"),
    ("feed.channels.empty", "このカテゴリのチャンネルはありません"),
    ("feed.channels.showFeed", "このチャンネルのフィードを表示"),
    ("feed.items.title", "フィード"),
    ("feed.items.empty", "フィード項目がありません"),
    ("feed.items.markRead", "既読"),
    ("feed.items.markAllRead", "すべて既読"),
    ("feed.items.loadMore", "さらに読み込む"),
    ("feed.channelFilter.label", "チャンネル: {title}"),
    ("feed.channelFilter.clear", "チャンネル絞り込みを解除"),
    ("feed.backfill", "このチャンネルの過去動画を取得"),
    ("feed.backfilling", "過去動画を取得中…"),
    ("feed.backfilled", "過去動画を {count} 件取り込みました"),
    ("feed.backfillPartial", "一部のタブで取得に失敗しました: {message}"),
    ("feed.backfillFailed", "過去動画の取得に失敗: {message}"),
    ("feed.readMarkFailed", "再生は開始しましたが既読の記録に失敗: {message}"),
    ("feed.markedAllRead", "すべて既読にしました"),
    ("feed.filters.unreadOnly", "未読のみ"),
    ("feed.filters.all", "すべて"),
    ("feed.filters.category", "カテゴリ"),
    ("feed.filters.kind", "種別"),
    ("feed.filters.kindVideo", "動画"),
    ("feed.filters.kindShort", "Shorts"),
    ("feed.filters.kindLive", "ライブ"),
    ("feed.filters.kindLiveNow", "ライブ中"),
    ("feed.filters.kindUpcoming", "配信予定"),
    ("feed.badge.live", "LIVE"),
    ("feed.badge.upcoming", "配信予定"),
    ("feed.broadcast.startedAt", "{time} 開始"),
    ("feed.broadcast.scheduledAt", "{time} 開始予定"),
    ("feed.broadcast.scheduledUnknown", "開始時刻未定"),
    ("feed.filters.groupByChannel", "チャンネル別"),
    ("feed.refresh", "今すぐ更新"),
    ("feed.refreshQueued", "更新を開始しました"),
    ("feed.newItems", "{count} 件の新着を受信"),
    ("feed.statusEvent", "フィード状態: {message}"),
    ("feed.item.block", "チャンネルをブロック"),
];

const EN_MESSAGES: &[(&str, &str)] = &[
    ("app.title", "yt-browser (GPUI)"),
    ("app.subtitle", "Phase 4-2 Native Shell & UI Foundation"),
    ("nav.shell", "Shell"),
    ("nav.components", "Components"),
    ("nav.virtual_list", "Virtual List"),
    ("nav.image_cache", "Image Cache"),
    ("nav.os_bridge", "OS Bridge"),
    ("settings.ui.theme", "Color theme"),
    ("settings.ui.theme.dark", "Dark"),
    ("settings.ui.theme.light", "Light"),
    ("settings.ui.theme.system", "Follow system"),
    ("settings.ui.density", "List density"),
    ("settings.ui.density.comfortable", "Comfortable"),
    ("settings.ui.density.compact", "Compact"),
    ("settings.ui.language", "UI language"),
    ("settings.ui.language.ja", "日本語"),
    ("settings.ui.language.en", "English"),
    ("common.close", "Close"),
    ("common.cancel", "Cancel"),
    ("common.confirm", "Confirm"),
    ("common.open", "Open"),
    ("common.enabled", "Enabled"),
    ("common.disabled", "Disabled"),
    ("shell.status.data_dir", "Data directory: {path}"),
    (
        "shell.status.mode.isolated",
        "Isolated perf mode (IPC & registry suppressed)",
    ),
    (
        "shell.status.mode.custom",
        "Dev isolated mode (YB_DATA_DIR)",
    ),
    (
        "shell.status.mode.default",
        "Standard mode (Tauri-compatible path)",
    ),
    ("shell.status.db_ok", "SQLite connection: OK"),
    ("shell.status.deep_link", "Latest deep link: {url}"),
    ("shell.status.deep_link_none", "Latest deep link: none"),
    (
        "shell.input.placeholder",
        "Test Japanese IME input and Enter submit...",
    ),
    ("shell.input.submitted", "Submitted text: {text}"),
    ("shell.toggle.disable_input", "Disable text input"),
    ("shell.modal.open", "Open modal"),
    ("shell.modal.title", "Modal dialog (press ESC to close)"),
    (
        "shell.modal.body",
        "Verify focus trap and ESC key dismissal.",
    ),
    ("shell.toast.show", "Show toast"),
    (
        "shell.toast.sample",
        "Toast notification #{count} (dismiss or auto-hide)",
    ),
    (
        "shell.vlist.summary",
        "{total} items total (density: {density} / visible + overscan only)",
    ),
    (
        "shell.vlist.row",
        "Row #{index} — Virtual list item (constant-time render)",
    ),
    (
        "shell.cache.summary",
        "Cache: {items}/{max_items} items · {bytes}/{max_bytes} B · Evictions: {evictions}",
    ),
    ("shell.cache.load_demo", "Insert demo images (+4)"),
    ("shell.cache.clear", "Clear cache"),
    ("shell.os.copy_clip", "Copy to clipboard"),
    ("shell.os.read_clip", "Read clipboard"),
    ("shell.os.copied", "Copied to clipboard"),
    ("shell.os.clip_value", "Clipboard value: {text}"),
    ("shell.os.open_dialog", "Open file dialog"),
    ("shell.os.save_dialog", "Save file dialog"),
    ("shell.os.dialog_result", "Dialog result: {path}"),
    ("shell.os.notify", "Test desktop notification"),
    ("shell.os.notify_title", "yt-browser (GPUI)"),
    ("shell.os.notify_body", "Windows desktop notification test"),
    ("shell.os.open_data_dir", "Reveal data folder"),
    ("shell.os.monitors", "Connected monitors: {count}"),
    // ---- Phase 4-3a Nav 6 items & coming soon ----
    ("nav.play", "Play"),
    ("nav.feed", "Feed"),
    ("nav.search", "Search"),
    ("nav.library", "Library"),
    ("nav.settings", "Settings"),
    ("nav.queue", "Queue"),
    ("nav.comingSoon.title", "{name} (Coming soon)"),
    (
        "nav.comingSoon.body",
        "This screen will be migrated in subsequent phases (Phase 4-3b–4-8).",
    ),
    // ---- SetupWizard & Deps ----
    ("setup.title", "First-run Setup — Dependency Check"),
    (
        "setup.desc",
        "yt-browser uses mpv, yt-dlp, and deno for playback and metadata. Review their status below to get started.",
    ),
    ("setup.ok", "Get Started"),
    ("deps.loading", "Checking dependencies..."),
    ("deps.ok", "Available"),
    ("deps.missing", "Not found"),
    ("deps.recheck", "Recheck"),
    // ---- Play screen `/` ----
    ("play.title", "Play by URL / Video ID"),
    (
        "play.input.placeholder",
        "Enter a YouTube URL or 11-char video ID and press Enter...",
    ),
    ("play.btn.play", "Play"),
    ("play.btn.resume", "Resume ({position})"),
    ("play.btn.forceNormal", "Play in Window"),
    ("play.btn.forcePip", "Play in PiP"),
    ("play.resumeHint", "Resume point: {position} ({title})"),
    ("play.dbStatus", "SQLite schema v{version}"),
    ("play.dbError", "DB error: {message}"),
    ("play.ytdlp.checking", "Checking yt-dlp..."),
    ("play.ytdlp.found", "yt-dlp {version} ({path})"),
    ("play.ytdlp.missing", "yt-dlp not found"),
    ("play.ytdlp.update", "Update yt-dlp"),
    ("play.ytdlp.updating", "Updating..."),
    ("ytdlp.updated", "Updated yt-dlp: {output}"),
    ("ytdlp.updateFailed", "Failed to update yt-dlp: {message}"),
    // ---- deep link ----
    ("deeplink.playing", "Playing from deep link: {videoId}"),
    ("deeplink.imported", "Imported playlist \"{name}\" ({count} items)"),
    ("deeplink.unsupported", "Unsupported deep link URL"),
    ("deeplink.failed", "Deep link failed: {message}"),
    ("deeplink.queueFailed", "Failed to add to queue: {message}"),
    // ---- Playback error 7 categories ----
    ("player.failed", "Failed to play video {videoId}"),
    ("player.failed.detailLine", "{base} (Detail: {detail})"),
    ("player.failed.videoUnavailable", "Video unavailable ({reason})"),
    ("player.failed.reason.private", "Private video"),
    ("player.failed.reason.unavailable", "Unavailable or removed"),
    ("player.failed.reason.membersOnly", "Members-only video"),
    ("player.failed.reason.upcoming", "Upcoming premiere / live"),
    ("player.failed.reason.other", "Restricted or unreachable"),
    (
        "player.failed.cookieFailed",
        "Failed to read browser cookies. Check your settings",
    ),
    (
        "player.failed.blocked",
        "Playback was blocked by YouTube. Check yt-dlp updates or PO Token settings",
    ),
    (
        "player.failed.jsChallenge",
        "Failed to solve YouTube JS challenge. Verify deno / yt-dlp installation",
    ),
    (
        "player.failed.noFormat",
        "No matching stream format found. Check quality settings or yt-dlp",
    ),
    (
        "player.failed.network",
        "Network error while starting playback. Check your connection and retry",
    ),
    ("player.failed.action.openDeps", "Open Settings"),
    ("player.failed.action.openLogs", "Open Logs Folder"),
    // ---- Player card body ----
    ("player.section.title", "Active Players"),
    ("player.empty", "No active players. Start playback from a YouTube URL or video ID above."),
    ("player.resumeApplied", "Resumed from {position}"),
    ("player.error", "Playback error: {message}"),
    ("player.restarted", "Player #{id} crashed and was restarted"),
    ("player.pause", "Pause"),
    ("player.resume", "Resume"),
    ("player.close", "Close"),
    ("player.volume", "Vol"),
    ("player.speed", "Speed"),
    ("player.frameBack", "Prev frame"),
    ("player.frameForward", "Next frame"),
    ("player.quality", "Quality"),
    ("player.subtitle", "Subtitles"),
    ("player.subtitle.off", "Off"),
    ("player.subtitle.auto", "Auto"),
    ("player.pip.on", "Exit PiP"),
    ("player.pip.off", "PiP"),
    ("player.focus", "Focus"),
    ("player.screenshot", "Screenshot"),
    ("player.screenshot.saved", "Saved screenshot: {name}"),
    ("player.screenshot.openFolder", "Open Folder"),
    ("player.copyLink", "Copy Link"),
    ("player.copyLink.done", "Copied title and link"),
    ("player.channel.subscribe", "Subscribe"),
    ("player.channel.subscribed", "Subscribed"),
    ("player.channel.subscribing", "Subscribing..."),
    ("player.channel.subscribeDone", "Subscribed to \"{title}\""),
    ("player.desc.open", "Description"),
    ("player.desc.close", "Hide Description"),
    ("player.desc.loading", "Loading description..."),
    ("player.desc.empty", "No description."),
    ("player.desc.failed", "Failed to load description: {message}"),
    ("player.sponsor.skipped", "SponsorBlock: skipped {category}"),
    ("player.sponsor.notify", "SponsorBlock: entered {category}"),
    ("player.comingSoon.chat", "Chat (4-7)"),
    // ---- Phase 4-3c Shared video row / Related / Video actions / Shortcuts ----
    ("search.play", "Play"),
    ("search.block", "Block"),
    // ---- Phase 4-5 Search page /search ----
    ("search.title", "Search"),
    ("search.placeholder", "Search keywords"),
    ("search.button", "Search"),
    ("search.searching", "Searching…"),
    ("search.empty", "No results"),
    ("search.failed", "Search failed: {message}"),
    ("search.subscribe", "Subscribe"),
    ("search.views.count", "{count} views"),
    ("search.views.man", "{count}M views"),
    ("search.views.oku", "{count}B views"),
    ("search.loadMore", "Load more"),
    ("related.title", "Related videos"),
    ("related.show", "Show related videos"),
    ("related.hide", "Close related videos"),
    ("related.loading", "Loading…"),
    ("related.empty", "No related videos found"),
    ("related.failed", "Failed to fetch related videos: {message}"),
    ("blocked.added", "Blocked {title}"),
    ("blocked.addFailed", "Failed to block: {message}"),
    ("library.favorite.add", "Add to favorites"),
    ("library.favorite.remove", "Remove from favorites"),
    ("library.favorite.added", "Added to favorites"),
    ("library.favorite.removed", "Removed from favorites"),
    ("library.favorite.failed", "Favorite operation failed: {message}"),
    ("library.undo", "Undo"),
    ("library.restored", "Restored"),
    ("library.restoreFailed", "Restore failed: {message}"),
    ("library.watchLater.add", "Watch later"),
    ("library.watchLater.remove", "Remove from watch later"),
    ("library.watchLater.added", "Added to watch later"),
    ("library.watchLater.removed", "Removed from watch later"),
    ("library.watchLater.failed", "Watch later operation failed: {message}"),
    ("library.playlist.addTo", "Add to playlist"),
    ("library.playlist.none", "No playlists"),
    ("library.playlist.createAdd", "Create & add"),
    ("library.playlist.createFailed", "Failed to create playlist: {message}"),
    // ---- Phase 4-3b Loop / A-B / Queue / Bookmarks / Live wait ----
    ("player.loop.none", "Loop: off"),
    ("player.loop.all", "Loop: all"),
    ("player.loop.one", "Loop: one"),
    ("player.ab.off", "A-B: off"),
    ("player.ab.a", "A-B: point A"),
    ("player.ab.loop", "A-B: looping"),
    ("queue.tab.temp", "Temporary queue"),
    ("queue.add", "Add to queue"),
    ("queue.playNext", "Play next"),
    ("queue.added", "Added to queue"),
    ("queue.addedNext", "Added to play next"),
    ("queue.show", "Queue"),
    ("queue.panel.title", "Queue"),
    ("queue.play", "Play"),
    ("queue.clear", "Clear all"),
    ("queue.shuffle", "Shuffle rest"),
    ("queue.saveAsPlaylist", "Save as playlist"),
    ("queue.savedAsPlaylist", "Saved to playlist \"{name}\""),
    ("queue.saveAsPlaylistFailed", "Failed to save playlist: {message}"),
    ("queue.empty", "Queue is empty"),
    ("queue.startFailed", "Failed to start queue playback: {message}"),
    ("queue.persistFailed", "Failed to save queue: {message}"),
    ("queue.restoreFailed", "Failed to restore queue: {message}"),
    ("queue.remove", "Remove"),
    ("queue.playingBadge", "Playing"),
    ("queue.limitExceeded", "Queue reached the maximum limit ({max} items)"),
    ("library.playlist.added", "Added to \"{name}\""),
    ("library.playlist.addFailed", "Failed to add to playlist: {message}"),
    ("library.playlist.newPlaceholder", "Playlist name"),
    ("library.playlist.create", "Create"),
    ("library.playlist.moveUp", "Up"),
    ("library.playlist.moveDown", "Down"),
    ("library.playlist.queueStop", "Stop continuous playback"),
    ("bookmark.add", "Bookmark"),
    ("bookmark.tab", "Bookmarks"),
    ("bookmark.empty", "No bookmarks"),
    ("bookmark.saved", "Bookmark saved: {position}"),
    ("bookmark.duplicate", "This position is already saved: {position}"),
    ("bookmark.addFailed", "Failed to save bookmark: {message}"),
    ("bookmark.removed", "Bookmark removed"),
    ("bookmark.removeFailed", "Failed to remove bookmark: {message}"),
    ("bookmark.remove", "Remove"),
    ("bookmark.listFailed", "Failed to fetch bookmarks: {message}"),
    ("bookmark.play", "Play from this position"),
    ("bookmark.playFailed", "Failed to play from bookmark position: {message}"),
    ("bookmark.edit", "Edit"),
    ("bookmark.labelSave", "Save"),
    ("bookmark.labelSaved", "Label updated"),
    ("bookmark.labelFailed", "Failed to update label: {message}"),
    ("bookmark.labelPlaceholder", "Label (empty resets to timestamp)"),
    ("livewait.add", "Wait for stream"),
    ("livewait.waiting", "Waiting"),
    ("livewait.remove", "Stop waiting"),
    ("livewait.added", "Waiting for stream: {title}"),
    ("livewait.duplicate", "This video is already being waited on"),
    ("livewait.live", "Already live (not registered)"),
    ("livewait.playNow", "Play now"),
    ("livewait.ended", "Stream ended (not registered)"),
    ("livewait.notBroadcast", "Not a scheduled live or premiere (not registered)"),
    ("livewait.addFailed", "Failed to register live wait: {message}"),
    ("livewait.removed", "Stopped waiting"),
    ("livewait.removeFailed", "Failed to stop waiting: {message}"),
    ("livewait.listFailed", "Failed to fetch the wait list: {message}"),
    ("livewait.tab", "Waiting"),
    ("livewait.empty", "No streams being waited on"),
    ("livewait.scheduledUnknown", "Scheduled start unknown"),
    ("livewait.status", "Live wait: {message}"),
    // ---- PiP tile ----
    ("player.pipTile", "Tile PiP"),
    ("player.pipTile.count", "PiP windows: {count}"),
    ("player.pipTile.done", "Tiled {count} PiP windows"),
    ("player.pipTile.partial", "Tiled {ok}/{total} windows (failed: {message})"),
    ("player.pipTile.failed", "Failed to tile PiP windows: {message}"),
    ("player.pipTile.noMonitor", "No target monitor found"),
    // ---- Quality presets ----
    ("settings.quality.preset.1080", "1080p or lower (Default)"),
    ("settings.quality.preset.1080p60", "1080p 60fps preferred"),
    ("settings.quality.preset.av1", "1080p AV1 preferred"),
    ("settings.quality.preset.best", "Best quality (No limit)"),
    // ---- Subscription feed `/feed` (Phase 4-4) ----
    ("feed.title", "Subscription feed"),
    ("feed.subscribe.title", "Subscribe to a channel"),
    ("feed.subscribe.placeholder", "Channel ID (UC...) / URL / @handle"),
    ("feed.subscribe.button", "Subscribe"),
    ("feed.subscribed", "Subscribed to {title}"),
    ("feed.subscribeFailed", "Subscribe failed: {message}"),
    ("feed.unsubscribed", "Unsubscribed from {title}"),
    ("feed.unsubscribe", "Unsubscribe"),
    ("feed.failed", "Operation failed: {message}"),
    ("feed.category.label", "Category"),
    ("feed.category.none", "Uncategorized"),
    ("feed.category.placeholder", "Category name"),
    ("feed.category.add", "Add category"),
    ("feed.categoryAdded", "Added category \"{name}\""),
    ("feed.channels.title", "Subscribed channels"),
    ("feed.channels.filter", "Category to show"),
    ("feed.channels.empty", "No channels in this category"),
    ("feed.channels.showFeed", "Show this channel's feed"),
    ("feed.items.title", "Feed"),
    ("feed.items.empty", "No feed items"),
    ("feed.items.markRead", "Mark read"),
    ("feed.items.markAllRead", "Mark all read"),
    ("feed.items.loadMore", "Load more"),
    ("feed.channelFilter.label", "Channel: {title}"),
    ("feed.channelFilter.clear", "Clear channel filter"),
    ("feed.backfill", "Fetch this channel's past videos"),
    ("feed.backfilling", "Fetching past videos…"),
    ("feed.backfilled", "Imported {count} past videos"),
    ("feed.backfillPartial", "Fetching failed in some tabs: {message}"),
    ("feed.backfillFailed", "Failed to fetch past videos: {message}"),
    (
        "feed.readMarkFailed",
        "Playback started, but marking as read failed: {message}",
    ),
    ("feed.markedAllRead", "Marked all as read"),
    ("feed.filters.unreadOnly", "Unread only"),
    ("feed.filters.all", "All"),
    ("feed.filters.category", "Category"),
    ("feed.filters.kind", "Type"),
    ("feed.filters.kindVideo", "Videos"),
    ("feed.filters.kindShort", "Shorts"),
    ("feed.filters.kindLive", "Live"),
    ("feed.filters.kindLiveNow", "Live now"),
    ("feed.filters.kindUpcoming", "Upcoming"),
    ("feed.badge.live", "LIVE"),
    ("feed.badge.upcoming", "Upcoming"),
    ("feed.broadcast.startedAt", "Started {time}"),
    ("feed.broadcast.scheduledAt", "Starts {time}"),
    ("feed.broadcast.scheduledUnknown", "Start time TBD"),
    ("feed.filters.groupByChannel", "By channel"),
    ("feed.refresh", "Refresh now"),
    ("feed.refreshQueued", "Refresh started"),
    ("feed.newItems", "Received {count} new items"),
    ("feed.statusEvent", "Feed status: {message}"),
    ("feed.item.block", "Block channel"),
];

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn ja_and_en_have_identical_keys() {
        let ja_keys: BTreeSet<&str> = JA_MESSAGES.iter().map(|&(k, _)| k).collect();
        let en_keys: BTreeSet<&str> = EN_MESSAGES.iter().map(|&(k, _)| k).collect();
        assert_eq!(
            ja_keys.len(),
            JA_MESSAGES.len(),
            "duplicate keys in JA_MESSAGES"
        );
        assert_eq!(
            en_keys.len(),
            EN_MESSAGES.len(),
            "duplicate keys in EN_MESSAGES"
        );
        assert_eq!(ja_keys, en_keys);
    }

    #[test]
    fn placeholder_substitution_works() {
        assert_eq!(
            t_fmt(
                Language::Ja,
                "shell.status.data_dir",
                &[("path", r"C:\data")]
            ),
            r"データ保存先: C:\data"
        );
        assert_eq!(
            t_fmt(
                Language::En,
                "shell.status.data_dir",
                &[("path", r"C:\data")]
            ),
            r"Data directory: C:\data"
        );
        assert_eq!(
            format_placeholders("{a}-{b}-{missing}", &[("a", "1"), ("b", "2")]),
            "1-2-{missing}"
        );
    }

    #[test]
    fn language_from_setting_defaults_to_ja() {
        assert_eq!(Language::from_setting(None), Language::Ja);
        assert_eq!(Language::from_setting(Some("ja")), Language::Ja);
        assert_eq!(Language::from_setting(Some("en")), Language::En);
        assert_eq!(Language::from_setting(Some("fr")), Language::Ja);
    }

    #[test]
    fn undefined_key_returns_key_verbatim() {
        assert_eq!(t(Language::Ja, "missing.key"), "missing.key");
        assert_eq!(t(Language::En, "missing.key"), "missing.key");
    }
}
