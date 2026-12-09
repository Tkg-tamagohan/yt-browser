; yt-browser Windows NSIS installer script (Per-user, x64)
;
; 必須マクロ引数:
;   /DAPP_VERSION=<semver>      例: 0.14.0
;   /DAPP_EXE=<path>            ビルド・署名済み yt-browser.exe のパス
;   /DICON_PATH=<path>          crates/ytb-gpui/assets/icon.ico のパス
;   /DOUT_FILE=<path>           出力セットアップ exe のパス
;
; 任意マクロ引数:
;   /DAPP_VI_VERSION=<a.b.c.d>  VIProductVersion 用 4 節バージョン（既定: ${APP_VERSION}.0）
;   /DSIGN_UNINST_SCRIPT=<path> !uninstfinalize で呼び出す sign_windows.ps1 のパス（省略時は署名なし）
;
; 対応実行時オプション（Phase 4-8c / 旧 Tauri 版 v0.14.0 互換）:
;   /S        サイレント導入・アンインストール（UI ダイアログ非表示）
;   /P        パッシブ導入（インストール先選択をスキップし進捗表示後に自動終了）
;   /UPDATE   更新モード（既存 yt-browser.exe の終了・ロック解放を最大 15 秒待機してから上書き）
;   /R        インストール成功後に新 $INSTDIR\yt-browser.exe を自動起動

Unicode True
SetCompressor /SOLID lzma
RequestExecutionLevel user

!ifndef APP_VERSION
  !error "APP_VERSION macro must be defined (e.g. /DAPP_VERSION=0.14.0)"
!endif
!ifndef APP_EXE
  !error "APP_EXE macro must be defined (path to yt-browser.exe)"
!endif
!ifndef ICON_PATH
  !error "ICON_PATH macro must be defined (path to icon.ico)"
!endif
!ifndef OUT_FILE
  !error "OUT_FILE macro must be defined (path to output setup exe)"
!endif
!ifndef APP_VI_VERSION
  !define APP_VI_VERSION "${APP_VERSION}.0"
!endif

!define APP_NAME "yt-browser"
!define APP_PUBLISHER "Tkg-tamagohan"
!define APP_EXE_NAME "yt-browser.exe"
!ifndef UNINSTALL_REG_KEY
  !define UNINSTALL_REG_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}"
!endif
!ifndef START_MENU_SHORTCUT
  !define START_MENU_SHORTCUT "$SMPROGRAMS\${APP_NAME}.lnk"
  !define CLEANUP_LEGACY_START_MENU_SUBDIR
!endif

Name "${APP_NAME}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\${APP_NAME}"
InstallDirRegKey HKCU "${UNINSTALL_REG_KEY}" "InstallLocation"
BrandingText "${APP_NAME} ${APP_VERSION}"

!ifdef SIGN_UNINST_SCRIPT
  !uninstfinalize 'powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "${SIGN_UNINST_SCRIPT}" "%1"' = 0
!endif

!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"

!define MUI_ICON "${ICON_PATH}"
!define MUI_UNICON "${ICON_PATH}"
!define MUI_ABORTWARNING

!define MUI_PAGE_CUSTOMFUNCTION_PRE DirectoryPagePre
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "Japanese"
!insertmacro MUI_LANGUAGE "English"

VIProductVersion "${APP_VI_VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "ProductName" "${APP_NAME}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "CompanyName" "${APP_PUBLISHER}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "FileDescription" "${APP_NAME} Setup"
VIAddVersionKey /LANG=${LANG_ENGLISH} "FileVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "ProductVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "LegalCopyright" "Copyright (c) ${APP_PUBLISHER}"

Var IsUpdate
Var IsPassive
Var RelaunchAfterInstall
Var HadBackup
Var CmdParams

Function .onInit
  StrCpy $IsUpdate "0"
  StrCpy $IsPassive "0"
  StrCpy $RelaunchAfterInstall "0"
  StrCpy $HadBackup "0"

  ${GetParameters} $CmdParams

  ClearErrors
  ${GetOptions} $CmdParams "/UPDATE" $R0
  ${IfNot} ${Errors}
    StrCpy $IsUpdate "1"
  ${EndIf}

  ClearErrors
  ${GetOptions} $CmdParams "/P" $R0
  ${IfNot} ${Errors}
    StrCpy $IsPassive "1"
    SetAutoClose true
  ${EndIf}

  ClearErrors
  ${GetOptions} $CmdParams "/R" $R0
  ${IfNot} ${Errors}
    StrCpy $RelaunchAfterInstall "1"
  ${EndIf}
FunctionEnd

Function DirectoryPagePre
  ${If} $IsPassive == "1"
    Abort
  ${EndIf}
FunctionEnd

Section "Install"
  SetOutPath "$INSTDIR"

  ; 既存バイナリのロック確認（/UPDATE 時は最大 15 秒 = 30 回 x 500ms 待機、非 /UPDATE 時は即中断）
  ${If} ${FileExists} "$INSTDIR\${APP_EXE_NAME}"
    ${If} $IsUpdate == "1"
      StrCpy $R2 0
      ${Do}
        ClearErrors
        FileOpen $R1 "$INSTDIR\${APP_EXE_NAME}" a
        ${IfNot} ${Errors}
          FileClose $R1
          ${Break}
        ${EndIf}
        IntOp $R2 $R2 + 1
        ${If} $R2 >= 30
          DetailPrint "Existing ${APP_EXE_NAME} did not exit within 15 seconds."
          Abort "Existing ${APP_EXE_NAME} is still running. Please close it and try again."
        ${EndIf}
        Sleep 500
      ${Loop}
    ${Else}
      ClearErrors
      FileOpen $R1 "$INSTDIR\${APP_EXE_NAME}" a
      ${If} ${Errors}
        DetailPrint "Existing ${APP_EXE_NAME} is still running."
        Abort "Existing ${APP_EXE_NAME} is still running. Please close it and try again."
      ${EndIf}
      FileClose $R1
    ${EndIf}

    ; 上書き失敗時のロールバック用に既存バイナリを退避する
    Delete "$INSTDIR\${APP_EXE_NAME}.bak"
    ${If} ${FileExists} "$INSTDIR\${APP_EXE_NAME}.bak"
      Abort "Existing ${APP_EXE_NAME}.bak is locked. Please close ${APP_EXE_NAME} and try again."
    ${EndIf}
    ClearErrors
    Rename "$INSTDIR\${APP_EXE_NAME}" "$INSTDIR\${APP_EXE_NAME}.bak"
    ${If} ${Errors}
      Abort "Failed to back up existing ${APP_EXE_NAME}."
    ${EndIf}
    StrCpy $HadBackup "1"
  ${EndIf}

  ; SetOverwrite try を指定し、/S サイレント実行時の書込失敗でも即 Abort せず
  ; ${If} ${Errors} のロールバック分岐へ確実に到達させる（異常中断時は .onInstFailed でも復元）
  SetOverwrite try
  ClearErrors
  File "/oname=${APP_EXE_NAME}" "${APP_EXE}"
  ${If} ${Errors}
    ${If} $HadBackup == "1"
      Delete "$INSTDIR\${APP_EXE_NAME}"
      ClearErrors
      Rename "$INSTDIR\${APP_EXE_NAME}.bak" "$INSTDIR\${APP_EXE_NAME}"
      ${IfNot} ${Errors}
        StrCpy $HadBackup "0"
      ${EndIf}
    ${EndIf}
    Abort "Failed to write ${APP_EXE_NAME} to $INSTDIR."
  ${EndIf}
  SetOverwrite on

  ClearErrors
  WriteUninstaller "$INSTDIR\uninstall.exe"
  ${If} ${Errors}
    Abort "Failed to write uninstall.exe to $INSTDIR."
  ${EndIf}

  CreateShortcut "${START_MENU_SHORTCUT}" "$INSTDIR\${APP_EXE_NAME}" "" "$INSTDIR\${APP_EXE_NAME}" 0
!ifdef CLEANUP_LEGACY_START_MENU_SUBDIR
  ; 旧版がサブフォルダにショートカットを作成していた場合の残骸のみ空フォルダ条件で整理する
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"
!endif

  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0

  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "DisplayIcon" "$INSTDIR\${APP_EXE_NAME},0"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegDWORD HKCU "${UNINSTALL_REG_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_REG_KEY}" "NoRepair" 1
  WriteRegDWORD HKCU "${UNINSTALL_REG_KEY}" "EstimatedSize" "$0"

  ; WriteUninstaller 等の全書込完了後にのみバックアップを破棄し、失敗時は .onInstFailed へ復元を委ねる
  ${If} $HadBackup == "1"
    Delete "$INSTDIR\${APP_EXE_NAME}.bak"
    StrCpy $HadBackup "0"
  ${EndIf}
SectionEnd

Function .onInstSuccess
  ${If} $RelaunchAfterInstall == "1"
    Exec '"$INSTDIR\${APP_EXE_NAME}"'
  ${EndIf}
FunctionEnd

Function .onInstFailed
  ${If} $HadBackup == "1"
    ${If} ${FileExists} "$INSTDIR\${APP_EXE_NAME}.bak"
      Delete "$INSTDIR\${APP_EXE_NAME}"
      Rename "$INSTDIR\${APP_EXE_NAME}.bak" "$INSTDIR\${APP_EXE_NAME}"
    ${EndIf}
    StrCpy $HadBackup "0"
  ${EndIf}
FunctionEnd

Section "Uninstall"
  ; ユーザーデータ（%APPDATA%\io.github.tkg-tamagohan.yt-browser）および
  ; ログ（%LOCALAPPDATA%\io.github.tkg-tamagohan.yt-browser\logs）は既定で一切削除しない。
  ; 実行中バイナリが残ったままアンインストーラやレジストリだけ消える状態を防ぐため、
  ; 本体削除の成功を確認してからアンインストーラ・ショートカット・登録を削除する。
  ${If} ${FileExists} "$INSTDIR\${APP_EXE_NAME}"
    ClearErrors
    FileOpen $R1 "$INSTDIR\${APP_EXE_NAME}" a
    ${If} ${Errors}
      DetailPrint "Existing ${APP_EXE_NAME} is still running."
      Abort "Existing ${APP_EXE_NAME} is still running. Please close it and try again."
    ${EndIf}
    FileClose $R1
  ${EndIf}

  Delete "$INSTDIR\${APP_EXE_NAME}"
  ${If} ${FileExists} "$INSTDIR\${APP_EXE_NAME}"
    Abort "Failed to delete ${APP_EXE_NAME}. Please close it and try again."
  ${EndIf}

  Delete "$INSTDIR\${APP_EXE_NAME}.bak"
  ${If} ${FileExists} "$INSTDIR\${APP_EXE_NAME}.bak"
    Abort "Failed to delete ${APP_EXE_NAME}.bak. Please close ${APP_EXE_NAME} and try again."
  ${EndIf}

  Delete "$INSTDIR\uninstall.exe"
  Delete "${START_MENU_SHORTCUT}"
!ifdef CLEANUP_LEGACY_START_MENU_SUBDIR
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"
!endif
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "${UNINSTALL_REG_KEY}"
SectionEnd