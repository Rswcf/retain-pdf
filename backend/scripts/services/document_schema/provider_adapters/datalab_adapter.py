from __future__ import annotations

import html
import json
import re
from pathlib import Path
from typing import Any

from services.document_schema import default_block_derived
from services.document_schema import normalize_block_continuation_hint
from services.document_schema.provider_adapters.common.document_builder import build_document_record
from services.document_schema.provider_adapters.common.page_builder import build_page_record
from services.document_schema.providers import PROVIDER_DATALAB


_TEXT_FIELDS = ("text", "plain_text", "content", "value", "markdown", "html")
_TYPE_FIELDS = ("block_type", "blockType", "type", "label", "category", "kind")
_CHILD_FIELDS = (
    "blocks",
    "children",
    "items",
    "chunks",
    "cells",
    "spans",
    "lines",
    "sections",
    "paragraphs",
)
_PAGE_ID_RE = re.compile(r"(?:^|/)page[/_-](\d+)(?:/|$)", re.IGNORECASE)
_TAG_RE = re.compile(r"<[^>]+>")
_WS_RE = re.compile(r"\s+")


def looks_like_datalab_payload(payload: dict) -> bool:
    if not isinstance(payload, dict):
        return False
    if str(((payload.get("_meta") or {}).get("provider") or "")).strip().lower() == PROVIDER_DATALAB:
        return True
    if str(payload.get("provider", "") or "").strip().lower() == PROVIDER_DATALAB:
        return True
    if any(key in payload for key in ("request_id", "request_check_url", "requestCheckUrl")):
        return True
    coerced = _coerce_layout_payload(payload)
    if not isinstance(coerced, dict):
        return False
    return bool(
        coerced.get("children")
        or coerced.get("chunks")
        or coerced.get("pages")
        or str(coerced.get("provider", "") or "").strip().lower() == PROVIDER_DATALAB
    )


def build_datalab_document(
    payload: dict,
    document_id: str,
    source_json_path: Path,
    provider_version: str,
) -> dict:
    layout_payload = _coerce_layout_payload(payload)
    raw_pages = _extract_page_records(layout_payload)
    pages: list[dict] = []

    if raw_pages:
        for fallback_page_index, raw_page in enumerate(raw_pages):
            page_index = _page_index_from_obj(raw_page, fallback=fallback_page_index)
            page_blocks = _build_page_blocks(raw_page, page_index)
            pages.append(
                build_page_record(
                    {
                        "page_index": page_index,
                        "page": page_index + 1,
                        "width": _page_dimension(raw_page, "width"),
                        "height": _page_dimension(raw_page, "height"),
                        "unit": str(raw_page.get("unit", "pt") or "pt"),
                        "blocks": page_blocks,
                        "metadata": _page_metadata(raw_page),
                    }
                )
            )
    else:
        grouped: dict[int, list[tuple[str, dict]]] = {}
        for path, block in _iter_block_candidates(layout_payload, fallback_page_index=0):
            page_index = _page_index_from_obj(block, fallback=0)
            grouped.setdefault(page_index, []).append((path, block))
        for page_index in sorted(grouped):
            pages.append(
                build_page_record(
                    {
                        "page_index": page_index,
                        "page": page_index + 1,
                        "width": 0.0,
                        "height": 0.0,
                        "unit": "pt",
                        "blocks": _records_to_blocks(grouped[page_index], page_index),
                        "metadata": {},
                    }
                )
            )

    pages.sort(key=lambda item: int(item.get("page_index", 0) or 0))
    document = build_document_record(
        document_id=document_id,
        provider=PROVIDER_DATALAB,
        provider_version=provider_version,
        source_json_path=source_json_path,
        pages=pages,
        notes="Adapted from Datalab Marker JSON output.",
    )
    document["derived"]["provider_signals"] = {
        "provider": PROVIDER_DATALAB,
        "pages": len(pages),
        "blocks": sum(len(page.get("blocks", []) or []) for page in pages),
        "has_markdown": bool(payload.get("markdown")),
        "has_json": bool(payload.get("json")),
    }
    return document


def _coerce_layout_payload(payload: dict) -> dict:
    if not isinstance(payload, dict):
        return {}
    candidate = payload.get("json")
    if isinstance(candidate, str):
        try:
            parsed = json.loads(candidate)
            if isinstance(parsed, dict):
                return parsed
        except json.JSONDecodeError:
            return payload
    if isinstance(candidate, dict):
        return candidate
    result = payload.get("result")
    if isinstance(result, dict):
        nested = _coerce_layout_payload(result)
        if nested:
            return nested
    return payload


def _extract_page_records(payload: dict) -> list[dict]:
    for container in (
        payload,
        payload.get("document") if isinstance(payload.get("document"), dict) else {},
        payload.get("metadata") if isinstance(payload.get("metadata"), dict) else {},
    ):
        pages = container.get("pages") if isinstance(container, dict) else None
        if isinstance(pages, list) and all(isinstance(item, dict) for item in pages):
            return pages

    children = payload.get("children")
    if isinstance(children, list):
        page_nodes = [
            item
            for item in children
            if isinstance(item, dict) and _normalized_raw_label(item) in {"page", "document_page"}
        ]
        if page_nodes:
            return page_nodes
    return []


def _build_page_blocks(raw_page: dict, page_index: int) -> list[dict]:
    records: list[tuple[str, dict]] = []
    child_found = False
    for key in _CHILD_FIELDS:
        children = raw_page.get(key)
        if not isinstance(children, list):
            continue
        child_found = True
        for child_index, child in enumerate(children):
            if isinstance(child, dict):
                child_path = f"{key}[{child_index}]"
                records.extend(_iter_block_candidates(child, fallback_page_index=page_index, path=child_path))
    if not child_found:
        records.extend(_iter_block_candidates(raw_page, fallback_page_index=page_index))
    return _records_to_blocks(records, page_index)


def _records_to_blocks(records: list[tuple[str, dict]], fallback_page_index: int) -> list[dict]:
    page_records = []
    for path, raw_block in records:
        page_index = _page_index_from_obj(raw_block, fallback=fallback_page_index)
        if page_index != fallback_page_index:
            continue
        block = _build_block(raw_block, page_index=page_index, order=len(page_records), path=path)
        if block is not None:
            page_records.append(block)
    page_records.sort(key=lambda item: (_bbox_top(item.get("bbox", [])), _bbox_left(item.get("bbox", [])), item["order"]))
    for order, block in enumerate(page_records):
        block["order"] = order
        block["reading_order"] = order
        block["block_id"] = f"p{fallback_page_index + 1:03d}-b{order:04d}"
    return page_records


def _iter_block_candidates(
    obj: Any,
    *,
    fallback_page_index: int,
    path: str = "",
) -> list[tuple[str, dict]]:
    records: list[tuple[str, dict]] = []
    if isinstance(obj, dict):
        page_index = _page_index_from_obj(obj, fallback=fallback_page_index)
        if _is_block_candidate(obj):
            records.append((path, obj))
        for key in _CHILD_FIELDS:
            children = obj.get(key)
            if not isinstance(children, list):
                continue
            for index, child in enumerate(children):
                child_path = f"{path}.{key}[{index}]" if path else f"{key}[{index}]"
                records.extend(
                    _iter_block_candidates(
                        child,
                        fallback_page_index=page_index,
                        path=child_path,
                    )
                )
    elif isinstance(obj, list):
        for index, child in enumerate(obj):
            child_path = f"{path}[{index}]" if path else f"[{index}]"
            records.extend(
                _iter_block_candidates(
                    child,
                    fallback_page_index=fallback_page_index,
                    path=child_path,
                )
            )
    return records


def _is_block_candidate(obj: dict) -> bool:
    label = _normalized_raw_label(obj)
    if label in {"page", "document", "document_page"}:
        return False
    if _block_text(obj):
        return True
    if _bbox_from_any(obj) is not None:
        return label not in {"", "unknown"}
    return False


def _build_block(raw_block: dict, *, page_index: int, order: int, path: str) -> dict | None:
    bbox = _bbox_from_any(raw_block) or [0.0, 0.0, 0.0, 0.0]
    text = _block_text(raw_block)
    raw_label = _raw_label(raw_block)
    block_type, sub_type = _classify_block(raw_label, text)
    if not text and block_type == "text":
        return None

    policy = _policy(block_type, sub_type)
    layout_role = _layout_role(block_type, sub_type)
    semantic_role = _semantic_role(block_type, sub_type)
    structure_role = _structure_role(block_type, sub_type)
    tags = _tags(block_type, sub_type)
    confidence = _confidence(raw_block)
    content = {"kind": block_type, "text": text}
    if block_type in {"image", "table", "formula"}:
        content = {"kind": block_type, "text": text}

    return {
        "block_id": f"p{page_index + 1:03d}-b{order:04d}",
        "page_index": page_index,
        "order": order,
        "reading_order": order,
        "type": block_type,
        "sub_type": sub_type,
        "bbox": bbox,
        "geometry": {"bbox": bbox},
        "content": content,
        "text": text,
        "lines": [],
        "segments": [],
        "tags": tags,
        "derived": {
            **default_block_derived(),
            "role": sub_type if block_type == "text" else "",
            "by": "datalab_adapter",
            "confidence": confidence,
        },
        "layout_role": layout_role,
        "semantic_role": semantic_role,
        "structure_role": structure_role,
        "policy": policy,
        "continuation_hint": normalize_block_continuation_hint(None),
        "metadata": {
            "raw_id": str(raw_block.get("id", raw_block.get("block_id", "")) or ""),
            "raw_label": raw_label,
            "raw_path": path,
            "confidence": confidence,
        },
        "source": {
            "provider": PROVIDER_DATALAB,
            "raw_page_index": page_index,
            "raw_type": raw_label,
            "raw_sub_type": sub_type,
            "raw_bbox": bbox,
            "raw_text_excerpt": text[:200],
            "raw_path": path,
        },
        "provenance": {
            "provider": PROVIDER_DATALAB,
            "raw_label": raw_label,
            "raw_sub_type": sub_type,
            "raw_bbox": bbox,
            "raw_path": path,
        },
    }


def _raw_label(obj: dict) -> str:
    for key in _TYPE_FIELDS:
        value = obj.get(key)
        if value is not None:
            text = str(value).strip()
            if text:
                return text
    return "unknown"


def _normalized_raw_label(obj: dict) -> str:
    return _normalize_label(_raw_label(obj))


def _normalize_label(value: str) -> str:
    return re.sub(r"[^a-z0-9]+", "_", value.strip().lower()).strip("_") or "unknown"


def _classify_block(raw_label: str, text: str) -> tuple[str, str]:
    label = _normalize_label(raw_label)
    if any(token in label for token in ("formula", "equation", "math")):
        return "formula", "formula"
    if "table" in label:
        if "caption" in label or "title" in label:
            return "text", "table_caption"
        return "table", "table"
    if any(token in label for token in ("image", "picture", "figure")):
        if "caption" in label or "title" in label:
            return "text", "figure_caption"
        return "image", "figure"
    if "section_header" in label or "sectionheader" in label:
        return "text", "heading"
    if any(token in label for token in ("title", "heading")):
        return "text", "title" if "title" in label and "paragraph" not in label else "heading"
    if "header" in label:
        return "text", "header"
    if "footer" in label:
        return "text", "footer"
    if "page_number" in label or label == "page":
        return "text", "page_number"
    if "footnote" in label:
        return "text", "footnote"
    if any(token in label for token in ("list", "bullet")):
        return "text", "list_item"
    if text:
        return "text", "body"
    return "unknown", "unknown"


def _layout_role(block_type: str, sub_type: str) -> str:
    if block_type != "text":
        return "unknown"
    return {
        "title": "title",
        "heading": "heading",
        "body": "paragraph",
        "list_item": "paragraph",
        "figure_caption": "paragraph",
        "table_caption": "paragraph",
        "footnote": "footnote",
        "header": "header",
        "footer": "footer",
        "page_number": "page_number",
    }.get(sub_type, "unknown")


def _semantic_role(block_type: str, sub_type: str) -> str:
    if block_type != "text":
        return "unknown"
    if sub_type in {"header", "footer", "page_number", "footnote"}:
        return "metadata"
    if sub_type in {"title", "heading", "body", "list_item", "figure_caption", "table_caption"}:
        return "body"
    return "unknown"


def _structure_role(block_type: str, sub_type: str) -> str:
    if block_type != "text":
        return ""
    return {
        "title": "title",
        "heading": "heading",
        "body": "body",
        "list_item": "body",
        "figure_caption": "figure_caption",
        "table_caption": "table_caption",
        "footnote": "footnote",
    }.get(sub_type, "")


def _policy(block_type: str, sub_type: str) -> dict:
    if block_type != "text":
        return {"translate": False, "translate_reason": f"provider_non_text:{block_type}"}
    if sub_type in {"header", "footer", "page_number", "footnote"}:
        return {"translate": False, "translate_reason": f"provider_metadata:{sub_type}"}
    return {"translate": True, "translate_reason": f"provider_text:{sub_type}"}


def _tags(block_type: str, sub_type: str) -> list[str]:
    tags = [block_type]
    if sub_type and sub_type not in tags:
        tags.append(sub_type)
    return tags


def _block_text(obj: dict) -> str:
    for key in _TEXT_FIELDS:
        value = obj.get(key)
        if value is None:
            continue
        text = _value_to_text(value, strip_html=(key == "html"))
        if text:
            return text
    return ""


def _value_to_text(value: Any, *, strip_html: bool = False) -> str:
    if isinstance(value, str):
        text = value
    elif isinstance(value, (int, float)) and not isinstance(value, bool):
        text = str(value)
    else:
        return ""
    text = html.unescape(text)
    if strip_html or "<" in text and ">" in text:
        text = _TAG_RE.sub(" ", text)
    return _WS_RE.sub(" ", text).strip()


def _bbox_from_any(obj: dict) -> list[float] | None:
    for key in ("bbox", "bounding_box", "box", "rect", "rectangle", "coordinates", "polygon"):
        value = obj.get(key)
        bbox = _coerce_bbox(value)
        if bbox is not None:
            return bbox
    bbox = _coerce_bbox_from_fields(obj)
    if bbox is not None:
        return bbox
    return None


def _coerce_bbox(value: Any) -> list[float] | None:
    if isinstance(value, dict):
        field_bbox = _coerce_bbox_from_fields(value)
        if field_bbox is not None:
            return field_bbox
        return _coerce_bbox(value.get("bbox") or value.get("polygon"))
    if isinstance(value, list):
        flat_numbers = _flatten_numbers(value)
        if len(flat_numbers) == 4:
            x0, y0, x1_or_w, y1_or_h = flat_numbers
            if x1_or_w >= x0 and y1_or_h >= y0:
                return _normalize_bbox([x0, y0, x1_or_w, y1_or_h])
            return _normalize_bbox([x0, y0, x0 + max(0.0, x1_or_w), y0 + max(0.0, y1_or_h)])
        if len(flat_numbers) >= 8 and len(flat_numbers) % 2 == 0:
            xs = flat_numbers[0::2]
            ys = flat_numbers[1::2]
            return _normalize_bbox([min(xs), min(ys), max(xs), max(ys)])
    return None


def _coerce_bbox_from_fields(obj: dict) -> list[float] | None:
    if all(key in obj for key in ("x0", "y0", "x1", "y1")):
        return _normalize_bbox([obj["x0"], obj["y0"], obj["x1"], obj["y1"]])
    if all(key in obj for key in ("left", "top", "right", "bottom")):
        return _normalize_bbox([obj["left"], obj["top"], obj["right"], obj["bottom"]])
    if all(key in obj for key in ("x", "y", "width", "height")):
        x = _number(obj.get("x"))
        y = _number(obj.get("y"))
        width = _number(obj.get("width"))
        height = _number(obj.get("height"))
        if None not in (x, y, width, height):
            return _normalize_bbox([x, y, x + max(0.0, width), y + max(0.0, height)])
    if all(key in obj for key in ("x", "y", "w", "h")):
        x = _number(obj.get("x"))
        y = _number(obj.get("y"))
        width = _number(obj.get("w"))
        height = _number(obj.get("h"))
        if None not in (x, y, width, height):
            return _normalize_bbox([x, y, x + max(0.0, width), y + max(0.0, height)])
    return None


def _normalize_bbox(values: list[Any]) -> list[float] | None:
    numbers = [_number(value) for value in values]
    if any(value is None for value in numbers):
        return None
    x0, y0, x1, y1 = [float(value) for value in numbers]
    left, right = sorted((x0, x1))
    top, bottom = sorted((y0, y1))
    return [left, top, right, bottom]


def _flatten_numbers(value: list[Any]) -> list[float]:
    numbers: list[float] = []
    for item in value:
        if isinstance(item, dict):
            if "x" in item and "y" in item:
                x = _number(item.get("x"))
                y = _number(item.get("y"))
                if x is not None and y is not None:
                    numbers.extend([x, y])
            continue
        if isinstance(item, list):
            numbers.extend(_flatten_numbers(item))
            continue
        number = _number(item)
        if number is not None:
            numbers.append(number)
    return numbers


def _number(value: Any) -> float | None:
    if isinstance(value, bool):
        return None
    if isinstance(value, (int, float)):
        return float(value)
    if isinstance(value, str):
        try:
            return float(value.strip())
        except ValueError:
            return None
    return None


def _page_index_from_obj(obj: dict, *, fallback: int) -> int:
    for key in ("id", "block_id", "path"):
        raw = str(obj.get(key, "") or "")
        match = _PAGE_ID_RE.search(raw)
        if match:
            return max(0, int(match.group(1)))
    for key in ("page_index", "page_idx"):
        value = _int_value(obj.get(key))
        if value is not None:
            return max(0, value)
    for key in ("page_number", "page_num"):
        value = _int_value(obj.get(key))
        if value is not None:
            return max(0, value - 1)
    value = _int_value(obj.get("page"))
    if value is not None:
        return max(0, value)
    return fallback


def _int_value(value: Any) -> int | None:
    if isinstance(value, bool):
        return None
    if isinstance(value, int):
        return value
    if isinstance(value, float) and value.is_integer():
        return int(value)
    if isinstance(value, str):
        try:
            return int(value.strip())
        except ValueError:
            return None
    return None


def _page_dimension(raw_page: dict, key: str) -> float:
    candidates = [key, f"page_{key}"]
    if key == "width":
        candidates.extend(["w"])
    else:
        candidates.extend(["h"])
    for candidate in candidates:
        value = _number(raw_page.get(candidate))
        if value is not None:
            return value
    dimensions = raw_page.get("dimensions")
    if isinstance(dimensions, dict):
        value = _number(dimensions.get(key))
        if value is not None:
            return value
    page_bbox = _bbox_from_any(raw_page)
    if page_bbox is not None and len(page_bbox) == 4:
        if key == "width":
            return max(0.0, float(page_bbox[2]) - float(page_bbox[0]))
        return max(0.0, float(page_bbox[3]) - float(page_bbox[1]))
    return 0.0


def _page_metadata(raw_page: dict) -> dict:
    metadata = raw_page.get("metadata") if isinstance(raw_page.get("metadata"), dict) else {}
    return {
        **metadata,
        "raw_id": str(raw_page.get("id", "") or ""),
        "raw_label": _raw_label(raw_page),
    }


def _confidence(raw_block: dict) -> float:
    for key in ("confidence", "score", "probability"):
        value = _number(raw_block.get(key))
        if value is not None:
            return max(0.0, min(1.0, value))
    return 0.0


def _bbox_top(bbox: list[Any]) -> float:
    return _number(bbox[1]) if len(bbox) >= 2 and _number(bbox[1]) is not None else 0.0


def _bbox_left(bbox: list[Any]) -> float:
    return _number(bbox[0]) if len(bbox) >= 1 and _number(bbox[0]) is not None else 0.0


__all__ = [
    "build_datalab_document",
    "looks_like_datalab_payload",
]
