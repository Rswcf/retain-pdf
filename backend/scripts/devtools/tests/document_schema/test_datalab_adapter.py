from pathlib import Path

import sys


REPO_SCRIPTS_ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(REPO_SCRIPTS_ROOT))


from services.document_schema.adapters import adapt_payload_to_document_v1
from services.document_schema.adapters import detect_ocr_provider
from services.document_schema.providers import PROVIDER_DATALAB


def test_datalab_adapter_builds_document_from_marker_like_payload() -> None:
    payload = {
        "_meta": {"provider": "datalab"},
        "request_id": "req_test",
        "json": {
            "children": [
                {
                    "id": "/page/0/Text/0",
                    "block_type": "Text",
                    "html": "<p>Hello <b>world</b></p>",
                    "polygon": [[10, 20], [180, 20], [180, 44], [10, 44]],
                },
                {
                    "id": "/page/0/SectionHeader/1",
                    "block_type": "SectionHeader",
                    "text": "Introduction",
                    "bbox": [10, 60, 190, 82],
                },
                {
                    "id": "/page/1/Table/0",
                    "block_type": "Table",
                    "html": "<table><tr><td>A</td></tr></table>",
                    "bbox": {"x": 20, "y": 30, "width": 120, "height": 80},
                },
            ]
        },
    }

    assert detect_ocr_provider(payload) == PROVIDER_DATALAB

    document = adapt_payload_to_document_v1(
        payload=payload,
        provider=PROVIDER_DATALAB,
        document_id="datalab-doc",
        source_json_path=Path("/tmp/datalab-doc.json"),
    )

    assert document["source"]["provider"] == PROVIDER_DATALAB
    assert document["page_count"] == 2
    first_block = document["pages"][0]["blocks"][0]
    assert first_block["text"] == "Hello world"
    assert first_block["policy"]["translate"] is True
    assert first_block["provenance"]["provider"] == PROVIDER_DATALAB

    heading = document["pages"][0]["blocks"][1]
    assert heading["sub_type"] == "heading"
    assert heading["policy"]["translate"] is True

    table = document["pages"][1]["blocks"][0]
    assert table["type"] == "table"
    assert table["policy"]["translate"] is False


def test_datalab_adapter_uses_pages_container_and_page_dimensions() -> None:
    payload = {
        "_meta": {"provider": "datalab"},
        "json": {
            "pages": [
                {
                    "width": 200,
                    "height": 300,
                    "blocks": [
                        {
                            "block_type": "Title",
                            "text": "Document Title",
                            "bbox": [10, 12, 180, 40],
                        }
                    ],
                }
            ]
        },
    }

    document = adapt_payload_to_document_v1(
        payload=payload,
        provider=PROVIDER_DATALAB,
        document_id="datalab-pages",
        source_json_path=Path("/tmp/datalab-pages.json"),
    )

    page = document["pages"][0]
    assert page["width"] == 200
    assert page["height"] == 300
    assert page["blocks"][0]["sub_type"] == "title"
    assert page["blocks"][0]["policy"]["translate"] is True


def test_datalab_adapter_derives_page_dimensions_from_page_bbox() -> None:
    payload = {
        "_meta": {"provider": "datalab"},
        "json": {
            "children": [
                {
                    "block_type": "Page",
                    "bbox": [0, 0, 1624, 2100],
                    "children": [
                        {
                            "block_type": "Text",
                            "text": "The first paragraph.",
                            "bbox": [180, 193, 1443, 489],
                        }
                    ],
                }
            ]
        },
    }

    document = adapt_payload_to_document_v1(
        payload=payload,
        provider=PROVIDER_DATALAB,
        document_id="datalab-page-bbox",
        source_json_path=Path("/tmp/datalab-page-bbox.json"),
    )

    page = document["pages"][0]
    assert page["width"] == 1624
    assert page["height"] == 2100
    assert page["blocks"][0]["bbox"] == [180.0, 193.0, 1443.0, 489.0]


def test_datalab_adapter_keeps_footnotes_schema_valid_and_non_translatable() -> None:
    payload = {
        "_meta": {"provider": "datalab"},
        "json": {
            "pages": [
                {
                    "width": 612,
                    "height": 792,
                    "blocks": [
                        {
                            "block_type": "Footnote",
                            "text": "1 Individual cases illustrate the scale.",
                            "bbox": [72, 690, 540, 720],
                        }
                    ],
                }
            ]
        },
    }

    document = adapt_payload_to_document_v1(
        payload=payload,
        provider=PROVIDER_DATALAB,
        document_id="datalab-footnote",
        source_json_path=Path("/tmp/datalab-footnote.json"),
    )

    footnote = document["pages"][0]["blocks"][0]
    assert footnote["sub_type"] == "footnote"
    assert footnote["layout_role"] == "footnote"
    assert footnote["semantic_role"] == "metadata"
    assert footnote["structure_role"] == "footnote"
    assert footnote["policy"] == {
        "translate": False,
        "translate_reason": "provider_metadata:footnote",
    }
