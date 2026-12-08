"""Point the README's relative links at GitHub before building release packages.

PyPI renders README.md as the project description but has no copy of the other
repository files, so a relative link such as `[COMPATIBILITY.md](COMPATIBILITY.md)`
opens a 404 there. The release workflow runs this before maturin reads the
README, rewriting relative Markdown links and images and HTML `href`/`src`
attributes into absolute GitHub URLs pinned to the release ref. Links become
`github.com/.../blob/<ref>/...` pages; images become
`raw.githubusercontent.com/.../<ref>/...` files so they display inline.
Absolute URLs, anchors (`#...`), and `mailto:` links are left alone.

Usage: python .github/scripts/absolute_readme_links.py OWNER/REPO REF
"""

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
README = ROOT / "README.md"

# `[text](target)` or `![alt](target "title")`; group 1 marks images.
MARKDOWN_LINK = re.compile(r"(!?)\[((?:[^\[\]]|\[[^\]]*\])*)\]\(\s*<?([^)\s>]+)>?((?:\s+\"[^\"]*\")?)\s*\)")
# `href="target"` or `src="target"` inside raw HTML.
HTML_ATTRIBUTE = re.compile(r"\b(href|src)=\"([^\"]+)\"")


def is_relative(target: str) -> bool:
    """Return whether `target` is a repository path rather than a URL or anchor."""
    return not re.match(r"[a-zA-Z][a-zA-Z0-9+.-]*:|#|//", target)


def absolute(target: str, repo: str, ref: str, image: bool) -> str:
    """Turn a repository-relative path into a GitHub URL at `ref`.

    Images use raw file URLs so PyPI can display them; other links use the
    rendered GitHub page.
    """
    path = target.removeprefix("./").lstrip("/")
    if image:
        return f"https://raw.githubusercontent.com/{repo}/{ref}/{path}"
    return f"https://github.com/{repo}/blob/{ref}/{path}"


def rewrite(text: str, repo: str, ref: str) -> str:
    """Return the README text with every relative link made absolute."""

    def markdown(match: re.Match[str]) -> str:
        """Rewrite one Markdown link or image if its target is relative."""
        bang, label, target, title = match.groups()
        if not is_relative(target):
            return match.group(0)
        return f"{bang}[{label}]({absolute(target, repo, ref, bool(bang))}{title})"

    def html(match: re.Match[str]) -> str:
        """Rewrite one HTML `href` or `src` attribute if its target is relative."""
        attribute, target = match.groups()
        if not is_relative(target):
            return match.group(0)
        return f'{attribute}="{absolute(target, repo, ref, attribute == "src")}"'

    return HTML_ATTRIBUTE.sub(html, MARKDOWN_LINK.sub(markdown, text))


def main() -> None:
    """Rewrite README.md in place for the repository and ref given on the command line."""
    if len(sys.argv) != 3 or "/" not in sys.argv[1] or not sys.argv[2]:
        raise SystemExit("Usage: absolute_readme_links.py OWNER/REPO REF")
    repo, ref = sys.argv[1], sys.argv[2]
    # Read and write bytes so Windows checkouts keep their CRLF line endings.
    text = README.read_bytes().decode("utf-8")
    README.write_bytes(rewrite(text, repo, ref).encode("utf-8"))
    print(f"Pointed README.md links at https://github.com/{repo}/blob/{ref}/")


if __name__ == "__main__":
    main()
