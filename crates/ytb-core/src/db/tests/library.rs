use super::vref;
use crate::db::*;
use crate::model::{LibrarySource, PlaylistEntry};

/// DB-LD-01: お気に入りの追加・一覧・削除（FR-7）。
/// 動画メタは videos 台帳から JOIN で取り、重複登録は新しい日時に更新しない。
#[test]
fn favorite_roundtrip() {
    let db = Db::connect_in_memory().unwrap();
    db.favorite_add(&vref("dQw4w9WgXcQ", "動画A")).unwrap();
    let list = db.favorite_list().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].title, "動画A");
    assert_eq!(list[0].channel_id.as_deref(), Some("UCchan000000000000001"));
    db.favorite_add(&vref("dQw4w9WgXcQ", "動画A")).unwrap();
    assert_eq!(db.favorite_list().unwrap().len(), 1);
    db.favorite_remove("dQw4w9WgXcQ").unwrap();
    assert!(db.favorite_list().unwrap().is_empty());
}

/// DB-LD-02: video_upsert は非空値で既存メタを補強し、空値は上書きしない。
/// channel_id が取れない入力は台帳では空文字になり、一覧では NULL で返す。
#[test]
fn video_upsert_merges_metadata() {
    let db = Db::connect_in_memory().unwrap();
    db.favorite_add(&vref("dQw4w9WgXcQ", "元タイトル")).unwrap();
    // 空タイトル・channel_id なしで再登録しても既存値を保つ
    let mut sparse = vref("dQw4w9WgXcQ", "");
    sparse.channel_id = None;
    db.favorite_add(&sparse).unwrap();
    let list = db.favorite_list().unwrap();
    assert_eq!(list[0].title, "元タイトル");
    assert_eq!(list[0].channel_id.as_deref(), Some("UCchan000000000000001"));
    // channel_id を一切持たない動画は NULLIF で None に見える
    let mut no_ch = vref("nochan12345", "無名");
    no_ch.channel_id = None;
    no_ch.channel_title = None;
    db.favorite_add(&no_ch).unwrap();
    let e = db
        .favorite_list()
        .unwrap()
        .into_iter()
        .find(|x| x.video_id == "nochan12345")
        .unwrap();
    assert_eq!(e.channel_id, None);
}

/// DB-LD-03: プレイリストの CRUD とアイテム順序（FR-7）。
/// position は末尾追加で連番、重複追加は位置を維持して無視される。
#[test]
fn playlist_crud_and_order() {
    let db = Db::connect_in_memory().unwrap();
    let pl = db.playlist_create("夜の選曲").unwrap();
    assert_eq!(pl.item_count, 0);
    db.playlist_add(pl.id, &vref("aaaaaaaaaa1", "A")).unwrap();
    db.playlist_add(pl.id, &vref("bbbbbbbbbb2", "B")).unwrap();
    // 重複追加は位置を維持して無視される
    db.playlist_add(pl.id, &vref("aaaaaaaaaa1", "A")).unwrap();
    let items = db.playlist_items(pl.id).unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].video_id, "aaaaaaaaaa1");
    assert_eq!(items[1].video_id, "bbbbbbbbbb2");
    assert_eq!(items[0].position, 0);
    // 一覧の item_count も 2
    assert_eq!(db.playlist_list().unwrap()[0].item_count, 2);
    // 途中削除でも残りの順序は変わらない
    db.playlist_remove(pl.id, "aaaaaaaaaa1").unwrap();
    let items = db.playlist_items(pl.id).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].video_id, "bbbbbbbbbb2");
    // リネームと削除
    db.playlist_rename(pl.id, "朝の選曲").unwrap();
    assert_eq!(db.playlist_list().unwrap()[0].name, "朝の選曲");
    db.playlist_delete(pl.id).unwrap();
    assert!(db.playlist_items(pl.id).unwrap().is_empty());
    assert!(db.playlist_list().unwrap().is_empty());
    // 存在しない id への rename / add は NotFound
    assert!(matches!(
        db.playlist_rename(999, "x"),
        Err(DbError::NotFound)
    ));
    assert!(matches!(
        db.playlist_add(999, &vref("cccccccccc3", "C")),
        Err(DbError::NotFound)
    ));
}

/// `playlist_items_page` の分割取得（FR-25、仕様決定 AR）。
/// `after_position` より後ろを `limit` 件返し、両省略で全件。
#[test]
fn playlist_items_page_ranges() {
    let db = Db::connect_in_memory().unwrap();
    let pl = db.playlist_create("分割").unwrap();
    db.playlist_add_many(
        pl.id,
        &[
            vref("aaaaaaaaaa1", "A"),
            vref("bbbbbbbbbb2", "B"),
            vref("cccccccccc3", "C"),
            vref("dddddddddd4", "D"),
        ],
    )
    .unwrap();
    let ids = |rows: &[PlaylistEntry]| rows.iter().map(|i| i.video_id.clone()).collect::<Vec<_>>();
    // 先頭 2 件
    let p1 = db.playlist_items_page(pl.id, None, Some(2)).unwrap();
    assert_eq!(ids(&p1), ["aaaaaaaaaa1", "bbbbbbbbbb2"]);
    // 末尾行の position から続き
    let p2 = db
        .playlist_items_page(pl.id, Some(p1[1].position), Some(2))
        .unwrap();
    assert_eq!(ids(&p2), ["cccccccccc3", "dddddddddd4"]);
    // 末尾以降は空、重複も無い
    let p3 = db
        .playlist_items_page(pl.id, Some(p2[1].position), Some(2))
        .unwrap();
    assert!(p3.is_empty());
    // 引数省略は従来の全件取得と同じ
    assert_eq!(db.playlist_items(pl.id).unwrap().len(), 4);
    let tail = db.playlist_items_page(pl.id, Some(1), None).unwrap();
    assert_eq!(ids(&tail), ["cccccccccc3", "dddddddddd4"]);
}

/// DB-LD-07: 項目順の一括書き換え（FR-11、仕様決定 T）。
/// 渡した順に position が振り直され、未登録プレイリストは NotFound。
/// 同一集合の検証はこの書き込みトランザクション内で行い、集合不一致・
/// 重複・件数違いは `MismatchedItems` で変更を破棄する。
#[test]
fn playlist_reorder_renumbers_positions() {
    let db = Db::connect_in_memory().unwrap();
    let pl = db.playlist_create("並べ替え").unwrap();
    db.playlist_add_many(
        pl.id,
        &[
            vref("aaaaaaaaaa1", "A"),
            vref("bbbbbbbbbb2", "B"),
            vref("cccccccccc3", "C"),
        ],
    )
    .unwrap();
    db.playlist_reorder(
        pl.id,
        &[
            "cccccccccc3".to_string(),
            "aaaaaaaaaa1".to_string(),
            "bbbbbbbbbb2".to_string(),
        ],
    )
    .unwrap();
    let items = db.playlist_items(pl.id).unwrap();
    assert_eq!(
        items
            .iter()
            .map(|i| i.video_id.as_str())
            .collect::<Vec<_>>(),
        ["cccccccccc3", "aaaaaaaaaa1", "bbbbbbbbbb2"]
    );
    assert_eq!(
        items.iter().map(|i| i.position).collect::<Vec<_>>(),
        [0, 1, 2]
    );
    assert!(matches!(
        db.playlist_reorder(999, &[]),
        Err(DbError::NotFound)
    ));
    // 集合不一致・重複・件数違いは MismatchedItems で既存順を破壊しない
    for bad in [
        vec!["aaaaaaaaaa1", "bbbbbbbbbb2", "dddddddddd4"], // 未登録項目
        vec!["aaaaaaaaaa1", "bbbbbbbbbb2", "bbbbbbbbbb2"], // 重複
        vec!["aaaaaaaaaa1", "bbbbbbbbbb2"],                // 件数不足
    ] {
        let ids: Vec<String> = bad.iter().map(|s| s.to_string()).collect();
        assert!(matches!(
            db.playlist_reorder(pl.id, &ids),
            Err(DbError::MismatchedItems)
        ));
    }
    assert_eq!(
        db.playlist_items(pl.id)
            .unwrap()
            .iter()
            .map(|i| i.video_id.as_str())
            .collect::<Vec<_>>(),
        ["cccccccccc3", "aaaaaaaaaa1", "bbbbbbbbbb2"]
    );
}

/// DB-LD-08: 取り込み用の一括追加（FR-10、仕様決定 R）。
/// 1 トランザクションで末尾追加し、重複は位置を維持して無視。
/// `published_at` は取り込み時点では未取得のまま（ソート時は末尾扱い）。
#[test]
fn playlist_add_many_appends_and_dedupes() {
    let db = Db::connect_in_memory().unwrap();
    let pl = db.playlist_create("取り込み").unwrap();
    db.playlist_add_many(
        pl.id,
        &[
            vref("aaaaaaaaaa1", "A"),
            vref("bbbbbbbbbb2", "B"),
            vref("cccccccccc3", "C"),
        ],
    )
    .unwrap();
    assert_eq!(db.playlist_items(pl.id).unwrap().len(), 3);
    // 途中に既存項目が混ざった再投入: 新規分だけ末尾追加、既存は位置維持
    db.playlist_add_many(pl.id, &[vref("bbbbbbbbbb2", "B"), vref("dddddddddd4", "D")])
        .unwrap();
    let items = db.playlist_items(pl.id).unwrap();
    assert_eq!(items.len(), 4);
    assert_eq!(
        items
            .iter()
            .map(|i| i.video_id.as_str())
            .collect::<Vec<_>>(),
        ["aaaaaaaaaa1", "bbbbbbbbbb2", "cccccccccc3", "dddddddddd4"]
    );
    // published_at は未投入のまま None
    assert!(items.iter().all(|i| i.published_at.is_none()));
    assert_eq!(db.playlist_list().unwrap()[0].item_count, 4);
    assert!(matches!(
        db.playlist_add_many(999, &[]),
        Err(DbError::NotFound)
    ));
}

/// DB-LD-09: 項目順の一括反転（FR-11、仕様決定 Z）。
/// 現在の項目が逆順で保存され、未登録プレイリストは NotFound。
/// 反転は冪等で、2 回適用すると元の順に戻る。
#[test]
fn playlist_reverse_flips_positions() {
    let db = Db::connect_in_memory().unwrap();
    let pl = db.playlist_create("反転").unwrap();
    db.playlist_add_many(
        pl.id,
        &[
            vref("aaaaaaaaaa1", "A"),
            vref("bbbbbbbbbb2", "B"),
            vref("cccccccccc3", "C"),
        ],
    )
    .unwrap();
    db.playlist_reverse(pl.id).unwrap();
    let items = db.playlist_items(pl.id).unwrap();
    assert_eq!(
        items
            .iter()
            .map(|i| i.video_id.as_str())
            .collect::<Vec<_>>(),
        ["cccccccccc3", "bbbbbbbbbb2", "aaaaaaaaaa1"]
    );
    assert_eq!(
        items.iter().map(|i| i.position).collect::<Vec<_>>(),
        [0, 1, 2]
    );
    db.playlist_reverse(pl.id).unwrap();
    assert_eq!(
        db.playlist_items(pl.id)
            .unwrap()
            .iter()
            .map(|i| i.video_id.as_str())
            .collect::<Vec<_>>(),
        ["aaaaaaaaaa1", "bbbbbbbbbb2", "cccccccccc3"]
    );
    // 空のプレイリストは成功のまま何もしない
    let empty = db.playlist_create("空").unwrap();
    db.playlist_reverse(empty.id).unwrap();
    assert!(db.playlist_items(empty.id).unwrap().is_empty());
    assert!(matches!(db.playlist_reverse(999), Err(DbError::NotFound)));
}

/// DB-LD-11: プレイリスト一覧の並べ替え（FR-35、仕様決定 BF）。
/// 新規作成は末尾（MAX(sort_order)+1）に入り、並べ替え結果は
/// `playlist_list` の順序に反映される。集合の不一致（欠落・余剰・重複）は
/// `MismatchedItems` で拒否して順序を変えない。
#[test]
fn playlist_reorder_lists_updates_list_order() {
    let db = Db::connect_in_memory().unwrap();
    let a = db.playlist_create("A").unwrap();
    let b = db.playlist_create("B").unwrap();
    let c = db.playlist_create("C").unwrap();
    assert_eq!([a.sort_order, b.sort_order, c.sort_order], [0, 1, 2]);
    let names = |db: &Db| {
        db.playlist_list()
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect::<Vec<_>>()
    };
    db.playlist_reorder_lists(&[c.id, a.id, b.id]).unwrap();
    assert_eq!(names(&db), ["C", "A", "B"]);
    assert_eq!(
        db.playlist_list()
            .unwrap()
            .iter()
            .map(|p| p.sort_order)
            .collect::<Vec<_>>(),
        [0, 1, 2]
    );
    for bad in [
        vec![c.id, a.id],            // 欠落
        vec![c.id, a.id, b.id, 999], // 余剰
        vec![c.id, a.id, a.id],      // 重複
        vec![c.id, a.id, 999],       // 未登録の id
    ] {
        assert!(matches!(
            db.playlist_reorder_lists(&bad),
            Err(DbError::MismatchedItems)
        ));
    }
    assert_eq!(names(&db), ["C", "A", "B"]);
    // 並べ替え後の新規作成も末尾に入る
    let d = db.playlist_create("D").unwrap();
    assert_eq!(d.sort_order, 3);
    assert_eq!(names(&db), ["C", "A", "B", "D"]);
}

/// DB-LD-12: 並べ替え前（全行 sort_order = 0）の既存データでも
/// 新規作成が末尾に入り、初回の並べ替え保存で 0..n-1 に正規化される
/// （FR-35、仕様決定 BF）。
#[test]
fn playlist_create_appends_after_legacy_zero_rows() {
    let db = Db::connect_in_memory().unwrap();
    let a = db.playlist_create("A").unwrap();
    let b = db.playlist_create("B").unwrap();
    db.lock()
        .unwrap()
        .execute("UPDATE playlists SET sort_order = 0", [])
        .unwrap();
    let c = db.playlist_create("C").unwrap();
    assert_eq!(c.sort_order, 1);
    let list = db.playlist_list().unwrap();
    assert_eq!(
        list.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        ["A", "B", "C"]
    );
    db.playlist_reorder_lists(&[a.id, b.id, c.id]).unwrap();
    assert_eq!(
        db.playlist_list()
            .unwrap()
            .iter()
            .map(|p| p.sort_order)
            .collect::<Vec<_>>(),
        [0, 1, 2]
    );
}

/// DB-LD-19: 「あとで見る」の登録・一覧・解除（FR-59、仕様決定 CJ）。
/// 動画メタは videos 台帳から JOIN で取り、一覧は追加が新しい順。
/// 重複登録は追加日時を変えない冪等、解除も冪等。
#[test]
fn watch_later_roundtrip() {
    let db = Db::connect_in_memory().unwrap();
    db.watch_later_add(&vref("dQw4w9WgXcQ", "動画A")).unwrap();
    db.watch_later_add(&vref("abcdefghijk", "動画B")).unwrap();
    let list = db.watch_later_list().unwrap();
    assert_eq!(list.len(), 2);
    // 同一秒の登録は順序不定なので id で拾ってメタの JOIN を検証する
    let a = list.iter().find(|w| w.video_id == "dQw4w9WgXcQ").unwrap();
    assert_eq!(a.title, "動画A");
    assert_eq!(a.channel_id.as_deref(), Some("UCchan000000000000001"));
    // 一覧の並びを確定的に検証するため、追加日時だけ直接書き換える
    {
        let conn = db.lock().unwrap();
        conn.execute(
            "UPDATE watch_later SET added_at = ?1 WHERE video_id = ?2",
            rusqlite::params!["2026-01-01 00:00:00", "dQw4w9WgXcQ"],
        )
        .unwrap();
        conn.execute(
            "UPDATE watch_later SET added_at = ?1 WHERE video_id = ?2",
            rusqlite::params!["2026-01-02 00:00:00", "abcdefghijk"],
        )
        .unwrap();
    }
    let list = db.watch_later_list().unwrap();
    assert_eq!(list[0].video_id, "abcdefghijk");
    assert_eq!(list[1].video_id, "dQw4w9WgXcQ");
    // 重複登録は追加日時を維持して無視される
    db.watch_later_add(&vref("dQw4w9WgXcQ", "動画A")).unwrap();
    let list = db.watch_later_list().unwrap();
    assert_eq!(list.len(), 2);
    let a = list.iter().find(|w| w.video_id == "dQw4w9WgXcQ").unwrap();
    assert_eq!(a.added_at, "2026-01-01 00:00:00");
    // 解除は未登録でも正常終了（冪等）
    db.watch_later_remove("dQw4w9WgXcQ").unwrap();
    db.watch_later_remove("dQw4w9WgXcQ").unwrap();
    assert_eq!(db.watch_later_list().unwrap().len(), 1);
}

/// DB-LD-20: watch_later の表示メタは videos 台帳の JOIN で取る。
/// channel_id を持たない動画は NULLIF で None に見える。
#[test]
fn watch_later_list_uses_ledger_meta() {
    let db = Db::connect_in_memory().unwrap();
    let mut no_ch = vref("nochan12345", "無名");
    no_ch.channel_id = None;
    no_ch.channel_title = None;
    db.watch_later_add(&no_ch).unwrap();
    let e = db.watch_later_list().unwrap().remove(0);
    assert_eq!(e.video_id, "nochan12345");
    assert_eq!(e.channel_id, None);
    assert_eq!(e.channel_title, None);
}

/// DB-LD-21: library_search は 4 区分を横断し、同一動画は 1 件へ
/// まとめてヒット区分を正準順で返す（FR-60、仕様決定 CK）。
/// タイトルとチャンネル名の部分一致で、履歴は台帳メタでも照合する。
#[test]
fn library_search_merges_sources() {
    let db = Db::connect_in_memory().unwrap();
    // 履歴行（台帳になくてもタイトルで拾う）
    {
        let conn = db.lock().unwrap();
        conn.execute(
            "INSERT INTO watch_history (video_id, title, last_watched_at)
             VALUES ('histonly001', '対象タイトルの履歴', '2026-01-01 00:00:00')",
            [],
        )
        .unwrap();
    }
    // お気に入り
    let mut fav = vref("favonly0001", "別物");
    fav.channel_title = Some("対象チャンネル".to_string());
    db.favorite_add(&fav).unwrap();
    // プレイリスト項目
    let pl = db.playlist_create("P").unwrap();
    db.playlist_add(pl.id, &vref("plonly00001", "対象の中身"))
        .unwrap();
    // あとで見る
    db.watch_later_add(&vref("wlonly00001", "対象のあとで見る"))
        .unwrap();
    // 4 区分すべてに属する動画（履歴は直接挿入）
    let shared = "sharedvideo";
    {
        let conn = db.lock().unwrap();
        conn.execute(
            "INSERT INTO watch_history (video_id, title, last_watched_at)
             VALUES (?1, '対象の共有動画', '2026-01-02 00:00:00')",
            [shared],
        )
        .unwrap();
    }
    db.favorite_add(&vref(shared, "対象の共有動画")).unwrap();
    db.playlist_add(pl.id, &vref(shared, "対象の共有動画"))
        .unwrap();
    db.watch_later_add(&vref(shared, "対象の共有動画")).unwrap();
    // 台帳のチャンネル名で履歴行を拾う経路: 登録→解除で台帳行だけ残す
    let mut led = vref("ledgeronly0", "台帳だけの動画");
    led.channel_title = Some("特別CH".to_string());
    db.favorite_add(&led).unwrap();
    // Phase 63（FR-54）で解除はスナップショットを返すようになった
    assert!(db.favorite_remove("ledgeronly0").unwrap().is_some());
    {
        let conn = db.lock().unwrap();
        conn.execute(
            "INSERT INTO watch_history (video_id, title, last_watched_at)
             VALUES ('ledgeronly0', '台帳だけの動画', '2026-01-03 00:00:00')",
            [],
        )
        .unwrap();
    }

    let hits = db.library_search("対象", 100).unwrap();
    let ids: Vec<&str> = hits.iter().map(|h| h.video_id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "sharedvideo",
            "histonly001",
            "favonly0001",
            "plonly00001",
            "wlonly00001"
        ]
    );
    // 同一動画は 1 件にまとまり、sources は正準順（履歴→お気に入り→
    // プレイリスト→あとで見る）で返る
    let sh = hits.iter().find(|h| h.video_id == shared).unwrap();
    assert_eq!(
        sh.sources,
        vec![
            LibrarySource::History,
            LibrarySource::Favorites,
            LibrarySource::Playlists,
            LibrarySource::WatchLater
        ]
    );
    // 単一区分の動画も対応する sources だけを持つ
    assert_eq!(
        hits.iter()
            .find(|h| h.video_id == "histonly001")
            .unwrap()
            .sources,
        vec![LibrarySource::History]
    );
    // お気に入り動画はチャンネル名の一致で拾った（台帳 JOIN）
    assert_eq!(
        hits.iter()
            .find(|h| h.video_id == "favonly0001")
            .unwrap()
            .sources,
        vec![LibrarySource::Favorites]
    );
    // 履歴行の channel 列が空でも台帳メタで照合する
    let led_hits = db.library_search("特別CH", 100).unwrap();
    assert_eq!(led_hits.len(), 1);
    assert_eq!(led_hits[0].video_id, "ledgeronly0");
    assert_eq!(led_hits[0].sources, vec![LibrarySource::History]);
    assert_eq!(led_hits[0].channel_title.as_deref(), Some("特別CH"));
}

/// DB-LD-22: library_search の検索語はワイルドカードとして効かず、
/// 空・空白のみは 0 件。limit は統合後の件数上限（FR-60、仕様決定 CK）。
#[test]
fn library_search_escapes_wildcards() {
    let db = Db::connect_in_memory().unwrap();
    db.favorite_add(&vref("pct00000001", "100% 達成")).unwrap();
    db.favorite_add(&vref("under000001", "アンダー_バー"))
        .unwrap();
    db.favorite_add(&vref("yen00000001", "円\\記号")).unwrap();
    db.favorite_add(&vref("decoy000001", "100X 別物")).unwrap();
    let ids = |q: &str| {
        db.library_search(q, 100)
            .unwrap()
            .iter()
            .map(|h| h.video_id.clone())
            .collect::<Vec<_>>()
    };
    // `%`・`_`・`\` はワイルドカードではなく文字として探す
    assert_eq!(ids("100%"), ["pct00000001"]);
    assert_eq!(ids("アンダー_バー"), ["under000001"]);
    assert_eq!(ids("円\\記号"), ["yen00000001"]);
    // 空・空白のみは 0 件（全件列挙の用途ではない。暫定解釈）
    assert!(ids("").is_empty());
    assert!(ids("   ").is_empty());
    // limit は統合後の件数上限
    assert_eq!(db.library_search("100", 1).unwrap().len(), 1);
}

/// DB-LD-16: お気に入り解除のスナップショット復元（FR-54、仕様決定 CE）。
/// `favorite_remove` は削除した行を返し、`favorite_restore` は
/// `added_at` を含む削除前の値で書き戻す。videos 台帳の表示メタも
/// スナップショットで補強される。
#[test]
fn favorite_remove_and_restore_snapshot() {
    let db = Db::connect_in_memory().unwrap();
    db.favorite_add(&vref("dQw4w9WgXcQ", "動画A")).unwrap();
    let before = db.favorite_list().unwrap().remove(0);

    let removed = db.favorite_remove("dQw4w9WgXcQ").unwrap().unwrap();
    assert_eq!(removed.video_id, before.video_id);
    assert_eq!(removed.title, before.title);
    assert_eq!(removed.channel_id, before.channel_id);
    assert_eq!(removed.added_at, before.added_at);
    assert!(db.favorite_list().unwrap().is_empty());
    // 対象行が無い解除はスナップショット無し
    assert!(db.favorite_remove("dQw4w9WgXcQ").unwrap().is_none());

    // 復元は登録日時（added_at）も削除前の値へ戻す
    db.favorite_restore(&removed).unwrap();
    let list = db.favorite_list().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].video_id, "dQw4w9WgXcQ");
    assert_eq!(list[0].title, "動画A");
    assert_eq!(list[0].added_at, before.added_at);

    // 冪等: 既に登録済みでも復元は失敗せず行は 1 件のまま
    db.favorite_restore(&removed).unwrap();
    assert_eq!(db.favorite_list().unwrap().len(), 1);
}

/// DB-LD-17: プレイリスト項目削除のスナップショット復元
/// （FR-54、仕様決定 CE）。`playlist_remove` は削除した行（元の
/// position 付き）を返し、`playlist_item_restore` は元位置が空いて
/// いれば元位置へ、埋まっていれば末尾へ挿す。
#[test]
fn playlist_remove_and_restore_snapshot() {
    let db = Db::connect_in_memory().unwrap();
    let pl = db.playlist_create("復元").unwrap();
    db.playlist_add_many(
        pl.id,
        &[
            vref("aaaaaaaaaa1", "A"),
            vref("bbbbbbbbbb2", "B"),
            vref("cccccccccc3", "C"),
        ],
    )
    .unwrap();

    // 中間項目の削除はスナップショット（元の position 付き）を返す
    let removed = db.playlist_remove(pl.id, "bbbbbbbbbb2").unwrap().unwrap();
    assert_eq!(removed.video_id, "bbbbbbbbbb2");
    assert_eq!(removed.position, 1);
    assert_eq!(removed.title, "B");
    // 対象行が無い削除はスナップショット無し
    assert!(db.playlist_remove(pl.id, "bbbbbbbbbb2").unwrap().is_none());

    // 元の position が空いていれば元位置へ復元される
    let v = vref(&removed.video_id, &removed.title);
    let restored = db
        .playlist_item_restore(pl.id, &v, removed.position)
        .unwrap();
    assert_eq!(restored.position, 1);
    let items = db.playlist_items(pl.id).unwrap();
    assert_eq!(
        items
            .iter()
            .map(|i| i.video_id.as_str())
            .collect::<Vec<_>>(),
        ["aaaaaaaaaa1", "bbbbbbbbbb2", "cccccccccc3"]
    );

    // 削除と復元の間に並べ替えが走って元位置が埋まった場合は末尾へ
    // 挿す（暫定: 途中削除の空き番を残したまま並べ替えると、
    // reorder が 0..n-1 に振り直して元位置を占有する）
    let removed2 = db.playlist_remove(pl.id, "bbbbbbbbbb2").unwrap().unwrap();
    db.playlist_reorder(
        pl.id,
        &["aaaaaaaaaa1".to_string(), "cccccccccc3".to_string()],
    )
    .unwrap();
    let v2 = vref(&removed2.video_id, &removed2.title);
    let restored2 = db
        .playlist_item_restore(pl.id, &v2, removed2.position)
        .unwrap();
    assert_eq!(restored2.position, 2);
    let items = db.playlist_items(pl.id).unwrap();
    assert_eq!(
        items
            .iter()
            .map(|i| i.video_id.as_str())
            .collect::<Vec<_>>(),
        ["aaaaaaaaaa1", "cccccccccc3", "bbbbbbbbbb2"]
    );

    // 冪等: 同一動画が既に登録済みなら既存行をそのまま返す
    let again = db
        .playlist_item_restore(pl.id, &v2, removed2.position)
        .unwrap();
    assert_eq!(again.position, 2);
    assert_eq!(db.playlist_items(pl.id).unwrap().len(), 3);

    // 存在しないプレイリストへの復元は NotFound
    assert!(matches!(
        db.playlist_item_restore(999, &v2, 0),
        Err(DbError::NotFound)
    ));

    // import_dump により復元世代が進んだ後は同一 ID の別リストへ復元させない（StaleSync）
    let stale_removed = db.playlist_remove(pl.id, "aaaaaaaaaa1").unwrap().unwrap();
    assert!(stale_removed.import_epoch.is_some());
    let mut dump = db.export_dump().unwrap();
    dump.playlists = vec![crate::model::ExportPlaylist {
        id: pl.id,
        name: "復元先別リスト".to_string(),
        sort_order: 0,
        items: vec![],
        source_list_id: None,
        synced_at: None,
    }];
    db.import_dump(&dump).unwrap();
    let v_stale = vref(&stale_removed.video_id, &stale_removed.title);
    assert!(matches!(
        db.playlist_item_restore_with_epoch(
            pl.id,
            &v_stale,
            stale_removed.position,
            stale_removed.import_epoch,
        ),
        Err(DbError::StaleSync)
    ));
    assert!(db.playlist_items(pl.id).unwrap().is_empty());
}

/// DB-LD-45: `playlist_sync_apply` の非破壊差分追記同期（FR-101、仕様決定 EG）。
/// 未登録動画のみ `MAX(position)+1` へ追記して `added_count` を返し、既存の並び（`FR-11` の手動並べ替え・
/// 削除空き番）と手動追加項目・`queue_state.current_index` を非破壊維持し、`video_upsert_with_published` で
/// 既存メタと `published_at` を補強・保護すること、`synced_at` 更新、不在 ID で `DbError::NotFound` を検証する。
#[test]
fn playlist_sync_apply_appends_non_destructively_and_preserves_order_and_queue() {
    let db = Db::connect_in_memory().unwrap();
    let pl = db.playlist_create("同期テスト").unwrap();
    assert_eq!(pl.source_list_id, None);
    assert_eq!(pl.synced_at, None);

    let pl = db
        .playlist_set_sync_meta(pl.id, "PLsync0001", "2026-05-01T00:00:00+00:00")
        .unwrap();
    assert_eq!(pl.source_list_id.as_deref(), Some("PLsync0001"));
    assert_eq!(pl.synced_at.as_deref(), Some("2026-05-01T00:00:00+00:00"));

    // 初期項目: existPub001 (published_at あり), nullPub0002 (title 空・published_at NULL),
    // removedRem3 (後でリモートから消える動画), manualAdd04 (ローカル手動追加)
    let mut sparse = vref("nullPub0002", "");
    sparse.channel_id = None;
    sparse.channel_title = None;
    sparse.thumbnail_url = None;

    db.playlist_add_many_with_published(
        pl.id,
        &[
            PlaylistImportItem {
                video: vref("existPub001", "既存1"),
                published_at: Some("2024-01-01T00:00:00+00:00".to_string()),
            },
            PlaylistImportItem {
                video: sparse,
                published_at: None,
            },
            PlaylistImportItem {
                video: vref("removedRem3", "リモート削除済み"),
                published_at: None,
            },
            PlaylistImportItem {
                video: vref("manualAdd04", "手動追加"),
                published_at: None,
            },
        ],
    )
    .unwrap();

    // FR-11 の並べ替え + 削除による空き番（position=1 を削除して 0, 2, 3 にする）
    db.playlist_reorder(
        pl.id,
        &[
            "manualAdd04".to_string(),
            "removedRem3".to_string(),
            "nullPub0002".to_string(),
            "existPub001".to_string(),
        ],
    )
    .unwrap();
    let _ = db.playlist_remove(pl.id, "removedRem3").unwrap();
    db.queue_playlist_save(pl.id, 2).unwrap();

    // 同期適用: existPub001 / nullPub0002 は既存、newItem0005 / newItem0006 が新規
    // nullPub0002 はメタ・published_at が補完され、existPub001 の既存 published_at は保護される
    let incoming = vec![
        PlaylistImportItem {
            video: vref("existPub001", "新しいタイトルは無視されない"),
            published_at: Some("2026-06-01T00:00:00+00:00".to_string()),
        },
        PlaylistImportItem {
            video: crate::model::VideoRef {
                video_id: "nullPub0002".to_string(),
                title: "補完タイトル2".to_string(),
                channel_id: Some("UCenriched00000000000001".to_string()),
                channel_title: Some("補完CH".to_string()),
                thumbnail_url: Some("https://i.ytimg.com/vi/nullPub0002/hq.jpg".to_string()),
            },
            published_at: Some("2026-05-02T00:00:00+00:00".to_string()),
        },
        PlaylistImportItem {
            video: vref("newItem0005", "新規5"),
            published_at: Some("2026-05-03T00:00:00+00:00".to_string()),
        },
        PlaylistImportItem {
            video: vref("newItem0006", "新規6"),
            published_at: None,
        },
    ];

    let (_, epoch0) = db.playlist_get_with_epoch(pl.id).unwrap().unwrap();
    let (updated, added) = db
        .playlist_sync_apply(
            pl.id,
            "PLsync0001",
            epoch0,
            &incoming,
            "2026-05-10T12:00:00+00:00",
        )
        .unwrap();
    assert_eq!(added, 2);
    assert_eq!(updated.item_count, 5);
    assert_eq!(updated.source_list_id.as_deref(), Some("PLsync0001"));
    assert_eq!(
        updated.synced_at.as_deref(),
        Some("2026-05-10T12:00:00+00:00")
    );

    let items = db.playlist_items(pl.id).unwrap();
    assert_eq!(
        items
            .iter()
            .map(|i| (i.video_id.as_str(), i.position))
            .collect::<Vec<_>>(),
        [
            ("manualAdd04", 0),
            ("nullPub0002", 2),
            ("existPub001", 3),
            ("newItem0005", 4),
            ("newItem0006", 5),
        ]
    );
    assert_eq!(items[1].title, "補完タイトル2");
    assert_eq!(
        items[1].channel_id.as_deref(),
        Some("UCenriched00000000000001")
    );
    assert_eq!(
        items[1].published_at.as_deref(),
        Some("2026-05-02T00:00:00+00:00")
    );
    // 既存の非 NULL published_at は COALESCE で保持される
    assert_eq!(
        items[2].published_at.as_deref(),
        Some("2024-01-01T00:00:00+00:00")
    );
    assert_eq!(
        items[3].published_at.as_deref(),
        Some("2026-05-03T00:00:00+00:00")
    );

    // queue_state.current_index が維持されること
    let q = db.queue_playlist_load().unwrap();
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].playlist_id, pl.id);
    assert_eq!(q[0].current_index, 2);

    // リモート 0 件同期は非破壊で added_count=0、synced_at のみ更新
    let (updated_empty, added_empty) = db
        .playlist_sync_apply(
            pl.id,
            "PLsync0001",
            epoch0,
            &[],
            "2026-05-11T00:00:00+00:00",
        )
        .unwrap();
    assert_eq!(added_empty, 0);
    assert_eq!(updated_empty.item_count, 5);
    assert_eq!(
        updated_empty.synced_at.as_deref(),
        Some("2026-05-11T00:00:00+00:00")
    );
    assert_eq!(db.playlist_items(pl.id).unwrap().len(), 5);

    // source_list_id 不一致時は StaleSync で拒否し、項目も synced_at も変更しない
    assert!(matches!(
        db.playlist_sync_apply(
            pl.id,
            "PLother0002",
            epoch0,
            &[PlaylistImportItem {
                video: vref("shouldSkip1", "混入禁止"),
                published_at: None,
            }],
            "2026-05-12T00:00:00+00:00",
        ),
        Err(DbError::StaleSync)
    ));
    assert_eq!(db.playlist_items(pl.id).unwrap().len(), 5);
    assert_eq!(
        db.playlist_get(pl.id)
            .unwrap()
            .unwrap()
            .synced_at
            .as_deref(),
        Some("2026-05-11T00:00:00+00:00")
    );

    // import_dump 実行後は同一 ID・同一 source_list_id の復元先に対しても古い epoch の同期適用を拒否する
    let mut dump = db.export_dump().unwrap();
    let imported_pl = dump.playlists[0].clone();
    dump.playlists = vec![crate::model::ExportPlaylist {
        id: imported_pl.id,
        name: "復元先リスト".to_string(),
        sort_order: 0,
        items: vec![],
        source_list_id: Some("PLsync0001".to_string()),
        synced_at: Some("2026-04-01T00:00:00+00:00".to_string()),
    }];
    db.import_dump(&dump).unwrap();
    assert!(matches!(
        db.playlist_sync_apply(
            pl.id,
            "PLsync0001",
            epoch0,
            &[PlaylistImportItem {
                video: vref("staleLeak01", "復元先への混入"),
                published_at: None,
            }],
            "2026-05-13T00:00:00+00:00",
        ),
        Err(DbError::StaleSync)
    ));
    assert!(db.playlist_items(pl.id).unwrap().is_empty());
    assert_eq!(
        db.playlist_get(pl.id)
            .unwrap()
            .unwrap()
            .synced_at
            .as_deref(),
        Some("2026-04-01T00:00:00+00:00")
    );

    // 新しい epoch では再び同期適用できる
    let (_, epoch1) = db.playlist_get_with_epoch(pl.id).unwrap().unwrap();
    assert!(epoch1 > epoch0);

    // playlist_get と不在 ID の DbError::NotFound
    let fetched = db.playlist_get(pl.id).unwrap().unwrap();
    assert_eq!(
        fetched.synced_at.as_deref(),
        Some("2026-04-01T00:00:00+00:00")
    );
    assert!(db.playlist_get(9999).unwrap().is_none());
    assert!(matches!(
        db.playlist_set_sync_meta(9999, "PLx", "2026-05-11T00:00:00+00:00"),
        Err(DbError::NotFound)
    ));
    assert!(matches!(
        db.playlist_sync_apply(9999, "PLx", epoch1, &[], "2026-05-11T00:00:00+00:00"),
        Err(DbError::NotFound)
    ));
}

/// A-1: `watch_history.title = ''` かつ `videos` 未登録の行が `channel_title` で
/// ヒットしても `library_search` が `NULL` 読み出しで失敗しないことを検証する。
#[test]
fn library_search_handles_empty_history_title_without_video_row() {
    let db = Db::connect_in_memory().unwrap();
    {
        let conn = db.lock().unwrap();
        conn.execute(
            "INSERT INTO watch_history (video_id, title, channel_title, last_watched_at)
             VALUES ('histnull001', '', '未購読の検索対象CH', '2026-01-01 00:00:00')",
            [],
        )
        .unwrap();
    }
    let hits = db.library_search("未購読の検索対象CH", 20).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].video_id, "histnull001");
    assert_eq!(hits[0].title, "");
    assert_eq!(hits[0].channel_title.as_deref(), Some("未購読の検索対象CH"));
    assert_eq!(hits[0].sources, vec![LibrarySource::History]);
}

/// A-2: `playlist_create_with_items` が単一トランザクションで作成・重複除外・
/// 同期メタ設定・実件数返却まで完結させることを検証する。
#[test]
fn playlist_create_with_items_sets_sync_meta_and_dedupes() {
    let db = Db::connect_in_memory().unwrap();
    let v1 = vref("vid00000001", "動画1");
    let v2 = vref("vid00000002", "動画2");
    let items = [
        PlaylistImportItem {
            video: v1.clone(),
            published_at: Some("2026-01-01T00:00:00+00:00".to_string()),
        },
        PlaylistImportItem {
            video: v1,
            published_at: None,
        },
        PlaylistImportItem {
            video: v2,
            published_at: None,
        },
    ];
    let pl = db
        .playlist_create_with_items(
            "一括作成PL",
            items
                .iter()
                .map(|it| (&it.video, it.published_at.as_deref())),
            Some(("PLsrc00001", "2026-05-01T00:00:00+00:00")),
        )
        .unwrap();
    assert_eq!(pl.name, "一括作成PL");
    assert_eq!(pl.item_count, 2);
    assert_eq!(pl.source_list_id.as_deref(), Some("PLsrc00001"));
    assert_eq!(pl.synced_at.as_deref(), Some("2026-05-01T00:00:00+00:00"));
    let stored = db.playlist_items(pl.id).unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0].video_id, "vid00000001");
    assert_eq!(stored[1].video_id, "vid00000002");
}

/// CD-03: 既存項目の `position` が `i64::MAX` に達している場合、`playlist_add` /
/// `playlist_add_many` / `playlist_item_restore`（元位置占有時）がラップアラウンドせず
/// `DbError::Io(InvalidData)` で拒否し、DB 状態を維持することを検証する。
#[test]
fn cd03_playlist_add_and_restore_reject_i64_max_position_overflow() {
    let db = Db::connect_in_memory().unwrap();
    let pl = db.playlist_create("上限テスト").unwrap();
    let v0 = vref("cd03vid0001", "先頭");
    let v1 = vref("cd03vid0002", "追加1");
    let v2 = vref("cd03vid0003", "追加2");
    db.playlist_add(pl.id, &v0).unwrap();
    {
        let conn = db.lock().unwrap();
        conn.execute(
            "UPDATE playlist_items SET position = ?3 WHERE playlist_id = ?1 AND video_id = ?2",
            rusqlite::params![pl.id, v0.video_id, i64::MAX],
        )
        .unwrap();
    }

    assert!(matches!(
        db.playlist_add(pl.id, &v1),
        Err(DbError::Io(ref e)) if e.kind() == std::io::ErrorKind::InvalidData
    ));
    assert!(matches!(
        db.playlist_add_many(pl.id, std::slice::from_ref(&v1)),
        Err(DbError::Io(ref e)) if e.kind() == std::io::ErrorKind::InvalidData
    ));
    assert!(matches!(
        db.playlist_item_restore(pl.id, &v1, i64::MAX),
        Err(DbError::Io(ref e)) if e.kind() == std::io::ErrorKind::InvalidData
    ));
    let stored = db.playlist_items(pl.id).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].position, i64::MAX);

    // ループ境界: `i64::MAX - 1` からの「新規 1 件＋既存重複」は `i64::MAX` まで追記でき、
    // 「新規 2 件」は 2 件目で `i64::MAX` 超過のためトランザクション全体が `InvalidData` でロールバックされる
    {
        let conn = db.lock().unwrap();
        conn.execute(
            "UPDATE playlist_items SET position = ?3 WHERE playlist_id = ?1 AND video_id = ?2",
            rusqlite::params![pl.id, v0.video_id, i64::MAX - 1],
        )
        .unwrap();
    }
    db.playlist_add_many(pl.id, &[v1.clone(), v0.clone()])
        .unwrap();
    let stored = db.playlist_items(pl.id).unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0].video_id, v0.video_id);
    assert_eq!(stored[0].position, i64::MAX - 1);
    assert_eq!(stored[1].video_id, v1.video_id);
    assert_eq!(stored[1].position, i64::MAX);

    db.playlist_remove(pl.id, &v1.video_id).unwrap();
    assert!(matches!(
        db.playlist_add_many(pl.id, &[v1.clone(), v2.clone()]),
        Err(DbError::Io(ref e)) if e.kind() == std::io::ErrorKind::InvalidData
    ));
    let stored = db.playlist_items(pl.id).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].position, i64::MAX - 1);

    // 負の復元位置は引き続き `InvalidData` で拒否し、
    // 旧版 DB 由来の `> u32::MAX` や負値の既存行があっても `i64` オーバーフローしない限り追記・復元は壊れない
    assert!(matches!(
        db.playlist_item_restore(pl.id, &v1, -1),
        Err(DbError::Io(ref e)) if e.kind() == std::io::ErrorKind::InvalidData
    ));
    let legacy_pos = crate::db::library::MAX_PLAYLIST_ITEM_POSITION + 1;
    {
        let conn = db.lock().unwrap();
        conn.execute(
            "UPDATE playlist_items SET position = ?3 WHERE playlist_id = ?1 AND video_id = ?2",
            rusqlite::params![pl.id, v0.video_id, legacy_pos],
        )
        .unwrap();
    }
    let restored_occ = db.playlist_item_restore(pl.id, &v1, legacy_pos).unwrap();
    assert_eq!(restored_occ.position, legacy_pos + 1);
    let stored = db.playlist_items(pl.id).unwrap();
    assert_eq!(
        stored
            .iter()
            .map(|it| (it.video_id.as_str(), it.position))
            .collect::<Vec<_>>(),
        vec![
            (v0.video_id.as_str(), legacy_pos),
            (v1.video_id.as_str(), legacy_pos + 1),
        ]
    );

    // 全既存行が負値でも `MAX(position) + 1 = 0` で追記できる（既存行は書き換えない）
    let pl_neg = db.playlist_create("負値旧行テスト").unwrap();
    db.playlist_add(pl_neg.id, &v0).unwrap();
    {
        let conn = db.lock().unwrap();
        conn.execute(
            "UPDATE playlist_items SET position = -1 WHERE playlist_id = ?1 AND video_id = ?2",
            rusqlite::params![pl_neg.id, v0.video_id],
        )
        .unwrap();
    }
    db.playlist_add(pl_neg.id, &v1).unwrap();
    assert_eq!(
        db.playlist_items(pl_neg.id)
            .unwrap()
            .iter()
            .map(|it| (it.video_id.as_str(), it.position))
            .collect::<Vec<_>>(),
        vec![(v0.video_id.as_str(), -1), (v1.video_id.as_str(), 0)]
    );
}
