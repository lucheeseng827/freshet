"""Where a plan is shown: the links a runner puts on each task, back to the plan.

A plan handed to a consumer that keeps it (one that holds plans for review, say)
can be shown there, and the consumer says where in its reply: ``url``, the plan's own
page, and ``model_url``, one model's place in it, with ``{model}`` standing for the
model's name. ``freshet submit --links FILE`` writes the two to a file, ``null`` where
the consumer named none. A runner reads that file into :class:`PlanLinks` and links
each task to its model, and the job or DAG to the plan: ``freshet-airflow`` in each
task's ``doc_md``, ``freshet-dagster`` in each op's description and its
materializations. Standard library only.

A link is taken only if it is an absolute ``http``/``https`` URL with nothing in it that
would end it early where a runner shows it (whitespace, a control character, ``<``,
``>``, ``"`` or a backtick): the rule ``freshet submit`` reads a reply by, and
dagron-state takes its links by.
"""

from __future__ import annotations

import json
import os
import pathlib
import unicodedata
from dataclasses import dataclass
from typing import Any, Mapping, Optional, Union
from urllib.parse import quote

__all__ = ["PlanLinks", "LinksInput", "LinkRefused", "is_link", "markdown_link"]

PathLike = Union[str, "os.PathLike[str]"]

_ENDS_A_LINK = frozenset('<>"`')


class LinkRefused(ValueError):
    """A link that is not one: not an http(s) URL, or a ``model_url`` without ``{model}``."""


def is_link(value: Any) -> bool:
    """An absolute ``http``/``https`` URL a runner can put in front of a person."""
    if not isinstance(value, str):
        return False
    lower = value[:8].lower()
    if lower.startswith("https://"):
        rest = value[8:]
    elif lower.startswith("http://"):
        rest = value[7:]
    else:
        return False
    return bool(rest) and not any(
        c.isspace() or unicodedata.category(c) == "Cc" or c in _ENDS_A_LINK for c in value
    )


def markdown_link(label: str, url: str) -> str:
    """``[label](<url>)``: the angle brackets keep a ``(`` or ``)`` in the URL from
    ending it, and :func:`is_link` has kept ``<`` and ``>`` out of it."""
    if not is_link(url):
        raise LinkRefused(f"not a link: {url!r}")
    return f"[{label}](<{url}>)"


@dataclass(frozen=True)
class PlanLinks:
    """The plan's page, and each model's place in it. Either may be ``None``."""

    url: Optional[str] = None
    model_url: Optional[str] = None

    def __post_init__(self) -> None:
        for key in ("url", "model_url"):
            value = getattr(self, key)
            if value is not None and not is_link(value):
                raise LinkRefused(f"`{key}` is not an http(s) link: {value!r}")
        if self.model_url is not None and "{model}" not in self.model_url:
            raise LinkRefused(f"`model_url` has no `{{model}}` in it: {self.model_url!r}")

    @classmethod
    def read(cls, source: Union[PathLike, Mapping[str, Any]]) -> "PlanLinks":
        """From what ``freshet submit --links`` wrote, or a consumer's reply as a mapping.

        Keys other than ``url`` and ``model_url`` are ignored; a missing or ``null``
        one is ``None``. A file that is not there is an error: ``freshet submit``
        writes one on every submit that succeeds, so a missing file means the submit
        failed, or never ran.
        """
        if isinstance(source, Mapping):
            raw: Any = source
        else:
            path = pathlib.Path(source)
            try:
                raw = json.loads(path.read_text(encoding="utf-8"))
            except json.JSONDecodeError as err:
                raise LinkRefused(f"{path} is not JSON: {err}") from None
        if not isinstance(raw, Mapping):
            raise LinkRefused(f"the links are an object with `url` and `model_url`, not {type(raw).__name__}")
        return cls(url=raw.get("url"), model_url=raw.get("model_url"))

    @classmethod
    def of(cls, value: "LinksInput") -> "PlanLinks":
        """What a runner's ``links=`` argument takes: ``None`` (no links), a
        :class:`PlanLinks`, the path ``freshet submit --links`` wrote, or a mapping."""
        if value is None:
            return cls()
        if isinstance(value, PlanLinks):
            return value
        return cls.read(value)

    def __bool__(self) -> bool:
        return self.url is not None or self.model_url is not None

    def model(self, name: str) -> Optional[str]:
        """``name``'s place in the plan: ``model_url`` with the name put in,
        percent-encoded; else the plan's own page; else ``None``."""
        if self.model_url is not None:
            return self.model_url.replace("{model}", quote(name, safe=""))
        return self.url

    def plan_markdown(self) -> Optional[str]:
        """The line a job's or a DAG's description links the plan with."""
        return markdown_link("The plan", self.url) if self.url is not None else None

    def model_markdown(self, name: str) -> Optional[str]:
        """The line a task's description links its model with: to its place in the
        plan where the consumer names one, else to the plan."""
        link = self.model(name)
        if link is None:
            return None
        return markdown_link("This model in the plan" if self.model_url is not None else "The plan", link)


LinksInput = Union[PlanLinks, PathLike, Mapping[str, Any], None]
