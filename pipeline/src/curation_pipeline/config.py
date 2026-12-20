"""Strongly-typed configuration and input descriptors for Phase 1 curation."""

from __future__ import annotations

import tomllib
from dataclasses import dataclass, field
from pathlib import Path


@dataclass(slots=True)
class RuntimeConfig:
    memory_limit: str = "24GB"
    threads: int = 0
    temp_directory: Path | None = None
    preserve_insertion_order: bool = False


@dataclass(slots=True)
class FilterConfig:
    excluded_collections: list[str] = field(
        default_factory=lambda: [
            "spotify_audio",
            "comics",
            "libgen_comics",
            "magazines_raw_scans",
            "ia_raw_camera_scans",
        ]
    )
    min_filesize_bytes: int = 4_096
    max_filesize_bytes: int = 524_288_000
    min_paper_citations: int = 10
    min_demand_score: float = 0.0


@dataclass(slots=True)
class BudgetConfig:
    target_budget_bytes: int = 20_000_000_000_000  # 20 TB decimal
    max_files_per_work: int = 1


@dataclass(slots=True)
class WeightConfig:
    w_syllabus: float = 5.0
    w_openalex: float = 3.0
    w_openlibrary: float = 2.5
    w_wikidata: float = 2.0
    w_oa_bonus: float = 0.5
    w_quality_tiebreak: float = 0.15


@dataclass(slots=True)
class CurationConfig:
    runtime: RuntimeConfig = field(default_factory=RuntimeConfig)
    filters: FilterConfig = field(default_factory=FilterConfig)
    budget: BudgetConfig = field(default_factory=BudgetConfig)
    weights: WeightConfig = field(default_factory=WeightConfig)

    def validate(self) -> None:
        if self.budget.target_budget_bytes <= 0:
            raise ValueError("target_budget_bytes must be > 0")
        if self.budget.max_files_per_work < 1:
            raise ValueError("max_files_per_work must be >= 1")
        if self.filters.min_filesize_bytes < 0:
            raise ValueError("min_filesize_bytes must be >= 0")
        if self.filters.max_filesize_bytes < self.filters.min_filesize_bytes:
            raise ValueError("max_filesize_bytes must be >= min_filesize_bytes")
        if self.filters.min_paper_citations < 0:
            raise ValueError("min_paper_citations must be >= 0")


@dataclass(slots=True)
class PipelineInputs:
    catalog_paths: list[str]
    output_dir: Path
    catalog_sqlite_table: str | None = None
    openlibrary_path: str | None = None
    opensyllabus_path: str | None = None
    wikidata_path: str | None = None
    openalex_path: str | None = None
    container_offsets_path: str | None = None
    keep_staged: bool = False
    duckdb_path: Path | None = None


def load_config(path: Path | None = None) -> CurationConfig:
    """Loads configuration from a TOML file, falling back to defaults."""
    cfg = CurationConfig()
    if path is None:
        return cfg

    raw = tomllib.loads(path.read_text(encoding="utf-8"))

    if rt := raw.get("runtime"):
        if "memory_limit" in rt:
            cfg.runtime.memory_limit = str(rt["memory_limit"])
        if "threads" in rt:
            cfg.runtime.threads = int(rt["threads"])
        if "temp_directory" in rt and rt["temp_directory"]:
            cfg.runtime.temp_directory = Path(rt["temp_directory"])
        if "preserve_insertion_order" in rt:
            cfg.runtime.preserve_insertion_order = bool(rt["preserve_insertion_order"])

    if flt := raw.get("filters"):
        if "excluded_collections" in flt:
            cfg.filters.excluded_collections = [str(x) for x in flt["excluded_collections"]]
        if "min_filesize_bytes" in flt:
            cfg.filters.min_filesize_bytes = int(flt["min_filesize_bytes"])
        if "max_filesize_bytes" in flt:
            cfg.filters.max_filesize_bytes = int(flt["max_filesize_bytes"])
        if "min_paper_citations" in flt:
            cfg.filters.min_paper_citations = int(flt["min_paper_citations"])
        if "min_demand_score" in flt:
            cfg.filters.min_demand_score = float(flt["min_demand_score"])

    if bdg := raw.get("budget"):
        if "target_budget_bytes" in bdg:
            cfg.budget.target_budget_bytes = int(bdg["target_budget_bytes"])
        elif "target_budget_tb" in bdg:
            cfg.budget.target_budget_bytes = int(float(bdg["target_budget_tb"]) * 1_000_000_000_000)
        if "max_files_per_work" in bdg:
            cfg.budget.max_files_per_work = int(bdg["max_files_per_work"])

    if w := raw.get("weights"):
        if "w_syllabus" in w:
            cfg.weights.w_syllabus = float(w["w_syllabus"])
        if "w_openalex" in w:
            cfg.weights.w_openalex = float(w["w_openalex"])
        if "w_openlibrary" in w:
            cfg.weights.w_openlibrary = float(w["w_openlibrary"])
        if "w_wikidata" in w:
            cfg.weights.w_wikidata = float(w["w_wikidata"])
        if "w_oa_bonus" in w:
            cfg.weights.w_oa_bonus = float(w["w_oa_bonus"])
        if "w_quality_tiebreak" in w:
            cfg.weights.w_quality_tiebreak = float(w["w_quality_tiebreak"])

    cfg.validate()
    return cfg
