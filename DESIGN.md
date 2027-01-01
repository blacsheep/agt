# DESIGN.md

## 1. Selected Design System
- Primary: **Microsoft Fluent 2** (https://fluent2.microsoft.design/layout) — `4px` base spacing grid with `2px / 6px / 10px` icon-alignment exceptions for tight desktop-like productivity tools.
- Optional Secondary (visual hierarchy & touch parity only): **Apple Human Interface Guidelines** (https://developer.apple.com/design/human-interface-guidelines/layout) — luminance hierarchy, whitespace before dividers, progressive disclosure, and `44×44` coarse-pointer hit targets.
- Rationale: AGT Studio is a local-first desktop/web multi-agent workspace targeting macOS (WKWebView) and modern browsers; a monochrome minimalist aesthetic pairs cleanly with Fluent 2's predictable `4px` rhythm and Apple HIG's calm hierarchy.

## 2. Spacing & Radii Tokens
- Base unit: `4px` (approved icon-snap exceptions: `2px`, `6px`, `10px`).
- Approved spacing ramp: `0 / 2 / 4 / 6 / 8 / 10 / 12 / 16 / 20 / 24 / 28 / 32 / 40 / 48px`.
- Approved radii (`:root` in `web/public/style.css`):
  - `--r-sm: 6px` (inputs, compact pills, dropdowns)
  - `--r-md: 10px` (cards, panels, toolbars)
  - `--r-lg: 14px` (dialogs, drawers, hero surfaces)
  - `999px` (avatars, status pills)
- Typography scale (new/updated rules): `11 / 12 / 13 / 14 / 16 / 20 / 24px` with `font-variant-numeric: tabular-nums` on all numeric KPIs, counts, and table cells.

## 3. Grid, Breakpoints & Containers
- Standard page max-width: `1360px` (`#page-agents`, `#page-resources`, `#page-usage`).
- Preferred responsive breakpoints for new styles:
  - Mobile: `<= 640px`
  - Narrow / Tablet: `<= 760px`
  - Desktop / Split panes: `>= 1100px`
- Prefer `@container` queries (`container-type: inline-size`) for data-dense widgets such as tables.

## 4. Color, Theme & Accessibility Rules
- Monochrome grayscale structure (`--canvas`, `--surface`, `--surface-2`, `--border`, `--text`, `--text-2`, `--text-3`); semantic hues (`--success`, `--warning`, `--danger`) strictly for status signals.
- Always sync `<meta name="color-scheme">` (`light dark` / `light` / `dark`) via `web/public/theme.js`.
- Minimum interactive target size: `24×24px` on desktop; `44×44px` under `@media (pointer: coarse)`.
- Never remove native focus outlines without a high-contrast `:focus-visible` replacement.
- Strictly honor Tauri CSP (`style-src 'self'`): zero inline `style="..."` attributes and zero inline `on*=` event handlers.

## 5. Browser Compatibility (WKWebView / Safari)
- Treat `closedby`, `field-sizing: content`, `commandfor`, `moveBefore()`, and `text-wrap: pretty` as progressive enhancements with lightweight feature-detected fallbacks.
- Keep all Chinese UI copy wrapped in single-quoted `$t('...')` with matching English entries in `web/public/locales/en.js`.
