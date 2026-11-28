---
name: DDG Agents Desktop (GPUI Native)
colors:
  surface: '#191919'
  surface-dim: '#111513'
  surface-bright: '#373737'
  surface-container-lowest: '#181818'
  surface-container-low: '#1b1e23'
  surface-container: '#202328'
  surface-container-high: '#252a31'
  surface-container-highest: '#2a2d33'
  on-surface: '#f2f2f2'
  on-surface-variant: '#b6bbc1'
  inverse-surface: '#f2f2f2'
  inverse-on-surface: '#191919'
  outline: '#505050'
  outline-variant: '#353535'
  surface-tint: '#92b6ff'
  primary: '#92b6ff'
  on-primary: '#191919'
  primary-container: '#30456b'
  on-primary-container: '#def0ff'
  inverse-primary: '#5c8aff'
  secondary: '#e5c07b'
  on-secondary: '#191919'
  secondary-container: '#2d2415'
  on-secondary-container: '#e1d4b8'
  tertiary: '#8ad3a6'
  on-tertiary: '#191919'
  tertiary-container: '#28332b'
  on-tertiary-container: '#c5e6cb'
  error: '#ff9292'
  on-error: '#191919'
  error-container: '#2c1a1c'
  on-error-container: '#f5c2c7'
  background: '#191919'
  on-background: '#f2f2f2'
  surface-variant: '#313740'
typography:
  ui-base:
    fontFamily: Inter
    fontSize: 15.4px
    fontWeight: '400'
    lineHeight: 20px
    letterSpacing: '0'
  ui-sm:
    fontFamily: Inter
    fontSize: 14px
    fontWeight: '400'
    lineHeight: 18px
    letterSpacing: '0'
  ui-xs:
    fontFamily: Inter
    fontSize: 12px
    fontWeight: '500'
    lineHeight: 15px
    letterSpacing: '0'
  terminal-mono:
    fontFamily: JetBrains Mono
    fontSize: 13.2px
    fontWeight: '400'
    lineHeight: 18px
    letterSpacing: '0'
rounded:
  sm: 3px
  DEFAULT: 4px
  md: 6px
  lg: 8px
  full: 9999px
spacing:
  unit: 4px
  xs: 4px
  sm: 6px
  md: 12px
  lg: 16px
---

# Design System: DDG Agents Desktop (GPUI Native)

## 1. Visual Theme & Atmosphere
DDG Agents is an ultra-dense, zero-fluff native desktop terminal and AI agent workspace built with Rust GPUI 0.2.2 and Ghostty VT (`native/src/main.rs`). Its atmosphere is **quiet, utilitarian, tool-first, and distraction-free**—there are no decorative cards, drop shadows, hero banners, or marketing chrome. Every pixel serves either navigation across agents/rooms or direct terminal legibility.

A narrow dark charcoal sidebar (`#191919`, `209px` wide at default 100% UI scale) separates cleanly via a crisp 1px graphite divider (`#353535`) from the main tabbed terminal workspace (`#111513` frame / `#191919` terminal surface). Color is strictly functional: neutral grays carry structure, while soft desaturated semantic accents communicate live agent state (`#92b6ff` working, `#f2ca80`/`#e5c07b` blocked/read-only/pin, `#8ad3a6`/`#9ece6a` done/connected, `#ff9292`/`#e06c75` error/security block).

## 2. Color Palette & Roles

### Primary Foundation
- **Charcoal Canvas (`#191919`):** Root app shell, left sidebar background, text input inset, and default terminal canvas (`terminal_canvas::DEFAULT_BG`).
- **Deep Pine Void (`#111513`):** Right-side workspace backdrop framing the top tab bar and terminal panes.
- **Graphite Rail (`#1b1e23`):** Settings modal left navigation rail (`settings_modal.rs`).
- **Slate Modal Surface (`#202328` / `#252525`):** Elevated overlay panels (`SettingsModal` at `#202328` with `#424851` border; `MachineModal` at `#252525` with `#505050` border).
- **Split Header Slate (`#252a31`):** Compact header strips on split terminal panes.
- **Active Row Graphite (`#2a2d33` / `#373737`):** Selected agent row (`#2a2d33`), selected room row and active top tab (`#373737`), hover rows (`#24272c` / `#262626`).
- **Hairline Structural Dividers (`#2b2b2b` / `#353535` / `#3a3f47`):** Footer separator (`#2b2b2b`), pane divider (`#2b2b2b`), sidebar vertical divider (`#353535`), agent tree connector guides (`#3a3f47`).

### Accent & Interactive
- **Periwinkle Working Blue (`#92b6ff`):** Working agent spinner, focused list border, active button border.
- **Cobalt Focus Ring (`#5c8aff` / `#80a8ff`):** Active split pane border (`#5c8aff`), focused modal text input border (`#80a8ff`).
- **Deep Cobalt Container (`#30456b` / `#273652`):** Active settings tab fill (`#30456b` with `#def0ff` text), focused agent keyboard cursor row (`#273652`).
- **Steel Hover (`#394354`):** Settings/action button hover surface.

### Typography & Text Hierarchy
- **Crisp Chalk (`#f2f2f2`):** Primary UI labels and default terminal foreground (`DEFAULT_FG`).
- **Soft Silver (`#d4d7dd` / `#b6bbc1`):** Inactive agent titles (`#d4d7dd`), section group headers and secondary labels (`#b6bbc1`).
- **Muted Steel (`#9a9a9a` / `#888888` / `#7c828d`):** Machine names (`#9a9a9a`), icons (`#888888`), relative timestamps (`#7c828d`).
- **Placeholder Dim (`#6e6e6e`):** Empty text input placeholders.

### Functional States
- **Amber Blocked / Read-Only (`#e5c07b` / `#f2ca80`):** Pinned icon, blocked `!` marker, `Read-only` pane banner (`#2d2415` fill, `#6b5225` border, `#e1d4b8` text), `Take Control` warning button.
- **Sage Mint Done / Connected (`#8ad3a6` / `#9ece6a`):** Connected machine dot, unread done dot (`#8ad3a6`), done ring (`#5d8f73`), valid SSH preview (`#9ece6a`), external input badge (`#28332b` / `#c5e6cb`).
- **Coral Crimson Error / Security Block (`#ff9292` / `#e06c75`):** Error ring+`!`, security-blocked host card (`#2c1a1c` fill, `#e06c75` border, `#f5c2c7` text).

## 3. Typography Rules
- **UI System Sans:** `.SystemUIFont` (mapped to `Inter` in Stitch) at `15.4px` base rem (`14.0px × 1.1` from `ui_scale.rs`), `14px` (`text-sm`) for sidebar rows and modals, `12px` (`text-xs`) for timestamps, badges, and split pane headers.
- **Terminal Monospace:** `JetBrains Mono` at `13.2px` (`12.0px × 1.1` from `ui_scale.rs`), tight `1.36` line-height, strictly reserved for terminal grid cells and raw SSH/command inputs.

## 4. Component Stylings
- **Sidebar (`209px` default):** `p_1p5` (`6px`), `gap_3` (`12px`). Top brand row (`14px` icon + `Ddg`), collapsible `Agents` section (flat `24px` rows with tree guides `#3a3f47`), collapsible `Rooms` section (machine headers with `6px` status dot + indented flat room rows), pinned bottom footer (`Add Machine` + `Settings`) separated by a 1px `#2b2b2b` border.
- **Top Tab Bar:** Compact horizontal bar (`28px` height) with numbered flat tabs (`1 icon name badge ×`, `#373737` active, `#262626` hover), unified `+` button, and optional right-aligned zoom indicator (`100%`).
- **Split Panes & Read-Only Banner:** Thin `22px` `#252a31` split header bar, `1px–2px` focus border (`#5c8aff` focused / `#2b2b2b` unfocused). Read-only panels show a slim `#2d2415` bar with `"Read-only"` and `"Take Control"`.
- **Modals (`MachineModal` & `SettingsModal`):** Flat `6px` rounded containers over `#000000aa` / `#00000088` scrim, 1px crisp borders (`#505050` / `#424851`), zero drop shadows, segmented pill tabs (`SSH | Docker | Container SSH` or left 140px rail `Agent Settings | Machine Settings | Version Info`).

## 5. Layout Principles
- **Two-Pane Desktop Shell:** Fixed resizable left sidebar (`209px` default, draggable 1px `#353535` divider) + flexible right workspace (`flex: 1`) containing only the top tab bar and edge-to-edge terminal panes.
- **No Redundant Chrome:** No top window search bars, no user account avatars, no bottom status bars, no nested cards. Every control stays inline and keyboard-accessible.

## 6. Design System Notes for Stitch Generation
- **Atmosphere Language:** Ultra-dense dark charcoal GPUI terminal workspace, flat hairline borders, zero drop shadows, calm neutral gray chrome with restrained semantic status dots.
- **Key Reference Surfaces:** Desktop Workspace (Sidebar + Numbered Top Tab Bar + Split Panes), Add Machine Modal, Settings Modal (3-tab rail), and Security Blocked Host Card.
