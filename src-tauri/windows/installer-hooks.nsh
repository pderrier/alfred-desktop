; Alfred Desktop — NSIS installer hooks (Tauri 2 `bundle.windows.nsis.installerHooks`).
;
; Why: Windows caches a shortcut's icon per (target path, icon index). The
; app icon changed in v0.5.0 but the exe path did not, so existing desktop /
; Start-menu shortcuts kept the old placeholder icon, even after an update
; (update mode does not touch shortcuts). Re-point every EXISTING Alfred
; shortcut at a dedicated .ico shipped next to the exe (a new path, so no
; stale cache entry) and tell Explorer to refresh. Shortcuts the user deleted
; are not recreated.

!macro ALFRED_REFRESH_SHORTCUT_ICON LNK
  ${If} ${FileExists} "${LNK}"
    CreateShortcut "${LNK}" "$INSTDIR\${MAINBINARYNAME}.exe" "" "$INSTDIR\icons\icon.ico" 0
    !insertmacro SetLnkAppUserModelId "${LNK}"
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ${If} ${FileExists} "$INSTDIR\icons\icon.ico"
    !insertmacro ALFRED_REFRESH_SHORTCUT_ICON "$DESKTOP\${PRODUCTNAME}.lnk"
    !insertmacro ALFRED_REFRESH_SHORTCUT_ICON "$SMPROGRAMS\${PRODUCTNAME}.lnk"
    !if "${STARTMENUFOLDER}" != ""
      !insertmacro ALFRED_REFRESH_SHORTCUT_ICON "$SMPROGRAMS\$AppStartMenuFolder\${PRODUCTNAME}.lnk"
    !endif
    ; SHCNE_ASSOCCHANGED: make Explorer reload icons now.
    System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
  ${EndIf}
!macroend
