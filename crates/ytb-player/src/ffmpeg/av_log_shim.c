#include <stdarg.h>
#include <stddef.h>

#if defined(_MSC_VER)
#define YTB_THREAD_LOCAL __declspec(thread)
#elif defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
#define YTB_THREAD_LOCAL _Thread_local
#else
#define YTB_THREAD_LOCAL __thread
#endif

#define YTB_AV_LOG_BUF_SIZE 2048

/* FFmpeg ヘッダへ依存せず libavutil の公開シンボルを前方宣言する。 */
extern int av_log_format_line2(void *ptr, int level, const char *fmt, va_list vl,
                               char *line, int line_size, int *print_prefix);
extern void av_log_set_callback(void (*callback)(void *, int, const char *, va_list));
extern void av_log_default_callback(void *avcl, int level, const char *fmt, va_list vl);

/* Rust 側（crates/ytb-player/src/ffmpeg/av_log.rs）が提供するコールバック。 */
extern int ytb_av_log_filter_level(int level);
extern void ytb_av_log_receive_line(int level, const char *buf, size_t len, int truncated);

static YTB_THREAD_LOCAL int ytb_print_prefix = 1;
static YTB_THREAD_LOCAL int ytb_in_av_log = 0;

static void ytb_av_log_trampoline(void *ptr, int level, const char *fmt, va_list vl) {
    char buf[YTB_AV_LOG_BUF_SIZE];
    int ret;
    int truncated;
    size_t len;

    if (fmt == NULL || ytb_in_av_log) {
        return;
    }
    /* av_log_format_line2 内の AVClass::item_name 等からの再入でスタック溢れしないよう C 側でも遮断する。 */
    ytb_in_av_log = 1;
    if (!ytb_av_log_filter_level(level)) {
        ytb_in_av_log = 0;
        return;
    }
    ret = av_log_format_line2(ptr, level, fmt, vl, buf, YTB_AV_LOG_BUF_SIZE, &ytb_print_prefix);
    if (ret < 0) {
        ytb_in_av_log = 0;
        return;
    }
    truncated = (ret >= YTB_AV_LOG_BUF_SIZE) ? 1 : 0;
    len = truncated ? (size_t)(YTB_AV_LOG_BUF_SIZE - 1) : (size_t)ret;
    buf[len] = '\0';
    ytb_av_log_receive_line(level, buf, len, truncated);
    ytb_in_av_log = 0;
}

void ytb_av_log_install_callback(void) {
    av_log_set_callback(ytb_av_log_trampoline);
}

void ytb_av_log_restore_default_callback(void) {
    av_log_set_callback(av_log_default_callback);
}

/* 決定論テスト用: va_list 経由の整形と長さクランプ経路を直接検証する。 */
void ytb_av_log_test_format_va(int level, const char *fmt, ...) {
    va_list vl;
    va_start(vl, fmt);
    ytb_av_log_trampoline(NULL, level, fmt, vl);
    va_end(vl);
}
