<script lang="ts">
  import { t, TONE_MAPPING_MPV } from "$lib/i18n";
  import {
    DEMUXER_MAX_BACK_BYTES_OPTIONS,
    DEMUXER_MAX_BYTES_OPTIONS,
    HWDEC_MODES,
    TONE_MAPPINGS,
  } from "$lib/settings-consts";

  let {
    loading,
    toneMapping = $bindable(),
    computePeak = $bindable(),
    mpvExtraArgs = $bindable(),
    networkTimeout = $bindable(),
    hwdec = $bindable(),
    demuxerMaxBytes = $bindable(),
    demuxerMaxBackBytes = $bindable(),
  }: {
    loading: boolean;
    toneMapping: string;
    computePeak: string;
    mpvExtraArgs: string;
    networkTimeout: number | undefined;
    hwdec: string;
    demuxerMaxBytes: string;
    demuxerMaxBackBytes: string;
  } = $props();
</script>

  <section class="panel panel--filled">
    <h2>{t("settings.hdr.title")}</h2>
    <p class="subtle desc">{t("settings.hdr.desc")}</p>
    <!-- 読み込み中と設定内容の出し分けはリマウントを避けるため
         hidden 切替（ヒットずれ対策、FR-80） -->
    <p class="subtle" class:hidden={!loading}>…</p>
    <div class:hidden={loading}>
      <label class="setting-row">
        {t("settings.hdr.toneMapping")}
        <select bind:value={toneMapping}>
          {#each TONE_MAPPINGS as m}
            <option value={m}>
              {m === "auto" ? t("settings.hdr.auto") : (TONE_MAPPING_MPV[m] ?? m)}
            </option>
          {/each}
        </select>
      </label>
      <label class="setting-row">
        {t("settings.hdr.computePeak")}
        <select bind:value={computePeak}>
          <option value="auto">{t("settings.hdr.auto")}</option>
          <option value="yes">{t("settings.hdr.yes")}</option>
          <option value="no">{t("settings.hdr.no")}</option>
        </select>
      </label>
      <label class="setting-row">
        {t("settings.hdr.extraArgs")}
        <input
          type="text"
          class="format-input"
          bind:value={mpvExtraArgs}
          placeholder="--target-colorspace-hint=yes"
        />
      </label>
      <p class="subtle desc">{t("settings.hdr.extraArgs.desc")}</p>
      <label class="setting-row">
        {t("settings.hdr.networkTimeout")}
        <input
          type="number"
          class="timeout-input"
          min="0"
          step="1000"
          bind:value={networkTimeout}
          placeholder="30000"
        />
      </label>
      <p class="subtle desc">{t("settings.hdr.networkTimeout.desc")}</p>
      <label class="setting-row">
        {t("settings.hdr.hwdec")}
        <select bind:value={hwdec}>
          {#each HWDEC_MODES as m}
            <option value={m}>{m}</option>
          {/each}
        </select>
      </label>
      <p class="subtle desc">{t("settings.hdr.hwdec.desc")}</p>
      <label class="setting-row">
        {t("settings.hdr.demuxerMaxBytes")}
        <select bind:value={demuxerMaxBytes}>
          {#each DEMUXER_MAX_BYTES_OPTIONS as v}
            <option value={v}>
              {v === "mpv" ? t("settings.hdr.auto") : v}
            </option>
          {/each}
        </select>
      </label>
      <label class="setting-row">
        {t("settings.hdr.demuxerMaxBackBytes")}
        <select bind:value={demuxerMaxBackBytes}>
          {#each DEMUXER_MAX_BACK_BYTES_OPTIONS as v}
            <option value={v}>
              {v === "mpv" ? t("settings.hdr.auto") : v}
            </option>
          {/each}
        </select>
      </label>
    </div>
  </section>

<style>
  .timeout-input {
    width: 110px;
    margin-top: 4px;
  }
</style>
