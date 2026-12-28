#!/usr/bin/env python3
"""Generate Russian GitHub Release notes for AuraBar using only the Python 3 stdlib."""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Dict, List, Optional, Tuple


CONVENTIONAL_RE = re.compile(
    r"^(?P<type>[A-Za-z]+)(?:\((?P<scope>[^)]+)\))?(?P<bang>!)?:\s*(?P<desc>.+?)\s*$"
)
BREAKING_BODY_RE = re.compile(r"^BREAKING[ -]CHANGE:", re.MULTILINE)

CATEGORIES: Tuple[Tuple[str, Tuple[str, ...]], ...] = (
    ("Новые возможности", ("feat", "feature", "enhancement")),
    ("Исправления", ("fix", "bug")),
    ("Улучшения", ("perf", "performance", "refactor")),
    ("Документация", ("docs", "documentation")),
    ("Сборка и обслуживание", ("ci", "build", "chore", "test", "deps", "dependencies")),
    ("Прочие изменения", ()),
)

TYPE_TO_CATEGORY: Dict[str, str] = {}
for _cat_title, _types in CATEGORIES:
    for _t in _types:
        TYPE_TO_CATEGORY[_t] = _cat_title


@dataclass(frozen=True)
class CommitEntry:
    full_sha: str
    short_sha: str
    category: str
    scope: Optional[str]
    description: str
    is_breaking: bool


def parse_bool(value: str) -> bool:
    normalized = value.strip().lower()
    if normalized in ("true", "1", "yes"):
        return True
    if normalized in ("false", "0", "no"):
        return False
    raise argparse.ArgumentTypeError(f"Expected 'true' or 'false', got: {value!r}")


def run_git(args: List[str], check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=check,
    )


def ref_exists(ref: str) -> bool:
    result = run_git(["rev-parse", "--verify", "--quiet", ref], check=False)
    return result.returncode == 0


def find_previous_tag(current_tag: str, target_ref: str) -> Optional[str]:
    result = run_git(
        ["tag", "--list", "v*", "--merged", target_ref, "--sort=-v:refname"],
        check=False,
    )
    if result.returncode != 0:
        return None
    for line in result.stdout.splitlines():
        candidate = line.strip()
        if candidate and candidate != current_tag:
            return candidate
    return None


def collect_commits(prev_tag: Optional[str], target_ref: str) -> List[CommitEntry]:
    rev_range = f"{prev_tag}..{target_ref}" if prev_tag else target_ref
    result = run_git(
        ["log", "--no-merges", "--pretty=format:%H%x1f%h%x1f%s%x1f%b%x1e", rev_range],
        check=False,
    )
    if result.returncode != 0:
        return []

    entries: List[CommitEntry] = []
    for raw_record in result.stdout.split("\x1e"):
        record = raw_record.strip("\r\n ")
        if not record:
            continue
        parts = record.split("\x1f")
        if len(parts) < 3:
            continue
        full_sha = parts[0].strip()
        short_sha = parts[1].strip()
        subject = parts[2].strip()
        body = parts[3] if len(parts) > 3 else ""

        match = CONVENTIONAL_RE.match(subject)
        if match:
            commit_type = match.group("type").lower()
            scope = match.group("scope").strip() if match.group("scope") else None
            description = match.group("desc").strip()
            is_breaking = bool(match.group("bang")) or bool(BREAKING_BODY_RE.search(body))
            category = TYPE_TO_CATEGORY.get(commit_type, "Прочие изменения")
        else:
            scope = None
            description = subject
            is_breaking = bool(BREAKING_BODY_RE.search(body))
            category = "Прочие изменения"

        entries.append(
            CommitEntry(
                full_sha=full_sha,
                short_sha=short_sha,
                category=category,
                scope=scope,
                description=description,
                is_breaking=is_breaking,
            )
        )
    return entries


def format_size(path: Path) -> str:
    if not path.is_file():
        return "—"
    size = path.stat().st_size
    if size < 1024:
        return f"{size} Б"
    if size < 1024 * 1024:
        return f"{size / 1024:.1f} КБ"
    return f"{size / (1024 * 1024):.2f} МБ"


def format_commit_line(entry: CommitEntry, repo: str) -> str:
    prefix = "⚠️ " if entry.is_breaking else ""
    scope_part = f"**{entry.scope}:** " if entry.scope else ""
    if repo:
        sha_part = f"[`{entry.short_sha}`](https://github.com/{repo}/commit/{entry.full_sha})"
    else:
        sha_part = f"`{entry.short_sha}`"
    return f"- {prefix}{scope_part}{entry.description} ({sha_part})"


def render_release_notes(
    tag: str,
    version: str,
    is_prerelease: bool,
    repo: str,
    assets_dir: Path,
    prev_tag: Optional[str],
    commits: List[CommitEntry],
) -> str:
    lines: List[str] = []

    if is_prerelease:
        lines.extend(
            [
                "> [!NOTE]",
                "> Это предварительная версия (pre-release) для тестирования. Возможны незавершённые изменения.",
                "",
            ]
        )

    if prev_tag is None:
        lines.extend(
            [
                "**AuraBar** — легковесная нативная плавающая сегментированная замена панели задач для Windows 11 на Rust (Win32 / DWM Acrylic / Direct2D / DirectWrite / WIC / COM / Shell / TSF), работающая строго в user-space без DLL-инжекта и хуков внутрь `explorer.exe`.",
                "",
                "- **0% CPU в простое:** событийная архитектура без фонового поллинга.",
                "- **Сегментированный дизайн:** раздельные плавающие сегменты с DWM Acrylic / Mica / SWCA и попиксельно-сглаженным `Solid`, Per-Monitor DPI v2 и мультимониторность.",
                "- **Умное автоскрытие (Intelli-Hide):** анти-мерцающее скрытие с полноширинной keep-alive зоной, поддержкой системных оверлеев (`Start`, `Search`, `Task View`, `Win+Space`) и динамическим `rcWork` при выключенном автоскрытии.",
                "- **Нативный системный трей (`WM_COPYDATA`):** user-space прокси `Shell_TrayWnd`, тёмная Fluent-сетка скрытых значков `^`, часы, громкость CoreAudio, сеть и переключатель раскладки через TSF.",
                "- **Нативное Fluent-окно настроек и защита игр:** live-настройки на Direct2D/DirectWrite, автозапуск без прав администратора и автоматическое скрытие в полноэкранных играх.",
                "",
            ]
        )

    lines.append("## Что изменилось")
    lines.append("")

    grouped: Dict[str, List[CommitEntry]] = {title: [] for title, _ in CATEGORIES}
    for commit in commits:
        grouped.setdefault(commit.category, []).append(commit)

    has_any_commits = False
    for title, _ in CATEGORIES:
        bucket = grouped.get(title, [])
        if not bucket:
            continue
        has_any_commits = True
        lines.append(f"### {title}")
        lines.append("")
        for entry in bucket:
            lines.append(format_commit_line(entry, repo))
        lines.append("")

    if not has_any_commits:
        lines.append("- Сборка релиза без новых коммитов.")
        lines.append("")

    if prev_tag is not None:
        if repo:
            lines.append(
                f"**Полный список изменений:** [`{prev_tag}...{tag}`](https://github.com/{repo}/compare/{prev_tag}...{tag})"
            )
        else:
            lines.append(f"**Полный список изменений:** `{prev_tag}...{tag}`")
        lines.append("")

    setup_name = f"AuraBar-{version}-windows-x64-setup.exe"
    portable_name = f"AuraBar-{version}-windows-x64-portable.zip"
    sums_name = "SHA256SUMS.txt"

    asset_rows = [
        (
            setup_name,
            format_size(assets_dir / setup_name),
            "Установщик (Windows 11 x64, автоматическая настройка `UIAccess` / `ZBID_UIACCESS`, ярлыки и автозапуск)",
        ),
        (
            portable_name,
            format_size(assets_dir / portable_name),
            "Portable-архив (без установки и прав администратора, режим `ZBID_DESKTOP`)",
        ),
        (
            sums_name,
            format_size(assets_dir / sums_name),
            "Контрольные суммы SHA-256",
        ),
    ]

    lines.extend(
        [
            "## Файлы релиза (Windows x64)",
            "",
            "| Файл | Размер | Описание |",
            "| --- | --- | --- |",
        ]
    )
    for filename, size_label, description in asset_rows:
        lines.append(f"| `{filename}` | {size_label} | {description} |")
    lines.append("")

    lines.extend(
        [
            "## Примечания по установке",
            "",
            "- **Системные требования:** Windows 11 (x64).",
            f"- **Рекомендуемый вариант (`{setup_name}`):** устанавливает AuraBar в `C:\\Program Files\\AuraBar`, автоматически создаёт локальный сертификат `CN=AuraBar Local UIAccess` и подписывает `aurabar.exe`. Это позволяет Windows 11 помещать панель в слой `ZBID_UIACCESS` поверх экрана «Представление задач» (`Win+Tab`).",
            f"- **Portable-версия (`{portable_name}`):** распакуйте и запускайте из любой папки без прав администратора. Работает в обычном слое `ZBID_DESKTOP` (`Win+Tab` перекрывает панель).",
            "- **Предупреждение Windows Defender SmartScreen:** релиз не подписан платным коммерческим сертификатом, поэтому при первом запуске Windows может показать экран SmartScreen. Нажмите **«Подробнее»** → **«Выполнить в любом случае»**. Подлинность скачанных файлов рекомендуется сверить по `SHA256SUMS.txt` (`Get-FileHash <файл> -Algorithm SHA256`).",
            "- **Аварийное восстановление панели задач Windows:** комбинация `Ctrl + Alt + Shift + Backspace` мгновенно завершает AuraBar и возвращает штатную панель Windows; принудительный возврат также доступен через `aurabar.exe --restore` (или ярлык «AuraBar — Восстановить панель Windows» в меню «Пуск`).",
        ]
    )

    if repo:
        lines.append(
            f"- **Документация:** [README.md](https://github.com/{repo}/blob/{tag}/README.md) · [CHANGELOG.md](https://github.com/{repo}/blob/{tag}/CHANGELOG.md)"
        )
    lines.append("")

    return "\n".join(lines)


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Generate Russian GitHub Release notes for AuraBar."
    )
    parser.add_argument("--tag", required=True, help="Release git tag (e.g. v0.1.0)")
    parser.add_argument("--version", required=True, help="Release version without leading v")
    parser.add_argument(
        "--is-prerelease",
        type=parse_bool,
        default=False,
        help="Whether this release is a pre-release (true|false)",
    )
    parser.add_argument(
        "--repo",
        required=True,
        help="GitHub repository in owner/name format (e.g. AlexVoin04/AuraBar)",
    )
    parser.add_argument(
        "--assets-dir",
        required=True,
        type=Path,
        help="Directory containing built release assets",
    )
    parser.add_argument(
        "--output",
        required=True,
        type=Path,
        help="Output Markdown file path",
    )
    return parser


def main(argv: Optional[List[str]] = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    target_ref = args.tag if ref_exists(f"refs/tags/{args.tag}") else "HEAD"
    prev_tag = find_previous_tag(args.tag, target_ref)
    commits = collect_commits(prev_tag, target_ref)

    markdown = render_release_notes(
        tag=args.tag,
        version=args.version,
        is_prerelease=args.is_prerelease,
        repo=args.repo.strip("/"),
        assets_dir=args.assets_dir,
        prev_tag=prev_tag,
        commits=commits,
    )

    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(markdown, encoding="utf-8", newline="\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
