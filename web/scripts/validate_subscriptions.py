"""Inspect or prepare subscriptions using the installed ytdl-sub version."""

import argparse
import json
import os
import re
import sys
import tempfile
from collections import Counter
from contextlib import redirect_stdout
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

import yaml

# ytdl-sub binds its console handlers to stdout when its modules are imported.
# Keep diagnostics away from the adapter's machine-readable stdout.
with redirect_stdout(sys.stderr):
    from ytdl_sub.config.config_file import ConfigFile
    from ytdl_sub.config.preset import Preset
    from ytdl_sub.subscriptions.subscription import FILE_PRESET_APPLY_KEY, Subscription
    from ytdl_sub.subscriptions.subscription_validators import SubscriptionValidator
    from ytdl_sub.utils.script import ScriptUtils
    from ytdl_sub.utils.yaml import load_yaml

PROFILE_KEYS = {
    "input": {"format", "ytdl_options", "date_range", "match_filters", "subtitles"},
    "output": {"output_options", "audio_extract", "video_tags", "nfo_tags", "chapters", "embed_thumbnail"},
}
YTDL_PROFILE_KEYS = {"format", "format_sort", "match_filter"}
OUTPUT_PROFILE_KEYS = {
    "output_directory", "file_name", "thumbnail_name", "info_json_name",
    "keep_files_before", "keep_files_after", "keep_max_files",
}


def profile_options(kind, text):
    options = yaml.safe_load(text)
    if not isinstance(options, dict) or not options:
        raise ValueError("Profile settings must be a non-empty YAML mapping.")
    if not options.keys() <= PROFILE_KEYS[kind]:
        raise ValueError("Allowed sections: " + ", ".join(sorted(PROFILE_KEYS[kind])))
    if "ytdl_options" in options and (
        not isinstance(options["ytdl_options"], dict)
        or not options["ytdl_options"].keys() <= YTDL_PROFILE_KEYS
    ):
        raise ValueError("Input ytdl_options supports format, format_sort, and match_filter.")
    if "output_options" in options and (
        not isinstance(options["output_options"], dict)
        or not options["output_options"].keys() <= OUTPUT_PROFILE_KEYS
    ):
        raise ValueError("Output options support paths, naming, and retention.")
    return options


def overlay(base, change):
    for key, value in change.items():
        if isinstance(value, dict) and isinstance(base.get(key), dict):
            overlay(base[key], value)
        else:
            base[key] = value


def load_config(path):
    if path is not None:
        return ConfigFile.from_file_path(path)
    if os.path.isfile("config.yaml"):
        return ConfigFile.from_file_path("config.yaml")
    return ConfigFile.default()


def flatten(document, config):
    entries = dict(document)
    if FILE_PRESET_APPLY_KEY in entries:
        config.presets.dict[FILE_PRESET_APPLY_KEY] = entries.pop(FILE_PRESET_APPLY_KEY)
    return SubscriptionValidator(
        name="", value=entries, config=config, presets=[], indent_overrides=[]
    ).subscription_dicts(
        global_presets_to_apply=[FILE_PRESET_APPLY_KEY]
        if FILE_PRESET_APPLY_KEY in document
        else []
    )


def profile_candidates(input_options, output_options):
    input_profile = dict(input_options)
    if isinstance(input_profile.get("subtitles"), dict):
        input_profile["subtitles"] = {
            key: value for key, value in input_profile["subtitles"].items()
            if key != "subtitles_name"
        }
    if input_profile:
        selector = str(input_profile.get("format", input_profile.get("ytdl_options", {}).get("format", "")))
        cap = re.search(r"height\s*<=\s*(\d+)", selector)
        label = [f"Max {cap[1]}p" if cap else "Input settings"]
        after = input_profile.get("date_range", {}).get("after")
        if isinstance(after, str) and after.startswith("today-"):
            label.append(f"last {after.removeprefix('today-')[:20]}")
        languages = input_profile.get("subtitles", {}).get("languages", [])
        if isinstance(languages, list) and languages:
            label.append(f"{', '.join(map(str, languages))[:25]} subtitles")
        yield {"kind": "input", "name": " · ".join(label), "settings": yaml.safe_dump(input_profile, allow_unicode=True)}

    output_profile = {
        key: output_options[key] for key in ("chapters", "embed_thumbnail", "audio_extract")
        if key in output_options
    }
    files = {
        key: value for key, value in output_options.get("output_options", {}).items()
        if key in OUTPUT_PROFILE_KEYS
    }
    if files:
        output_profile["output_options"] = files
    if output_profile:
        label = [f"Output {str(files.get('output_directory', 'settings')).rstrip('/')[:30]}"]
        after = files.get("keep_files_after")
        if isinstance(after, str) and after.startswith("today-"):
            label.append(f"keep {after.removeprefix('today-')[:20]}")
        if isinstance(files.get("keep_max_files"), int) and files["keep_max_files"] > 0:
            label.append(f"max {files['keep_max_files']} files")
        yield {"kind": "output", "name": " · ".join(label), "settings": yaml.safe_dump(output_profile, allow_unicode=True)}


def subscription_settings(merged, resolved):
    ytdl_options = {
        key: merged["ytdl_options"][key]
        for key in YTDL_PROFILE_KEYS
        if key in merged.get("ytdl_options", {})
    }
    input_options = {"ytdl_options": ytdl_options} if ytdl_options else {}
    for key in ("format", "date_range", "match_filters", "subtitles"):
        if key in merged:
            input_options[key] = resolved.get(key, merged[key])
    output_options = {"output_options": resolved.get("output_options", {})}
    for key in ("audio_extract", "video_tags", "nfo_tags", "chapters", "embed_thumbnail"):
        if key in merged:
            output_options[key] = resolved.get(key, merged[key])
    return input_options, output_options


def inventory(subscriptions):
    for subscription in subscriptions:
        merged = yaml.safe_load(subscription.as_yaml())["presets"][subscription.name]
        resolved = yaml.safe_load(subscription.resolved_yaml())
        download = resolved.get("download", [])
        input_options, output_options = subscription_settings(merged, resolved)
        urls = []
        for entry in download:
            value = entry["url"]
            urls.extend(value if isinstance(value, list) else [value])
        urls = list(dict.fromkeys(urls))
        archive = subscription.download_archive
        poster = resolved.get("overrides", {}).get("avatar_uncropped_thumbnail_file_name")
        artwork = None
        if isinstance(poster, str) and poster:
            artwork = {
                "template": poster,
                "files": [
                    sorted(mapping.file_names)
                    for mapping in sorted(
                        archive.mapping.entry_mappings.values(),
                        key=lambda mapping: mapping.upload_date,
                        reverse=True,
                    )
                ] if "{" in poster else [],
            }
        yield {
            "name": subscription.name,
            "category": str(resolved.get("overrides", {}).get("subscription_indent_1") or "Uncategorized"),
            "sources": urls,
            "poster": artwork,
            "output_directory": subscription.output_directory,
            "archive_entries": archive.num_entries,
            "input_options": yaml.safe_dump(input_options, allow_unicode=True),
            "output_options": yaml.safe_dump(output_options, allow_unicode=True),
            "profile_candidates": list(profile_candidates(input_options, output_options)),
        }


def catalog(document, config_path, subscription_path):
    preset = document.get(FILE_PRESET_APPLY_KEY, {})
    if not isinstance(preset, dict):
        preset = {FILE_PRESET_APPLY_KEY: preset}
    result = {
        "global_settings": [
            {"name": str(key), "settings": yaml.safe_dump(value, allow_unicode=True, sort_keys=False)}
            for key, value in preset.items()
        ],
        "entries": [],
    }
    try:
        config = load_config(config_path)
        subscriptions = Subscription.from_file_path(config=config, subscription_path=subscription_path)
        result["entries"] = list(inventory(subscriptions))
    except Exception as error:
        result["validation_error"] = str(error)
    return json.dumps(result)


def with_profiles(config, name, entry, profiles):
    effective = Preset.from_dict(config=config, preset_name=name, preset_dict=entry)
    effective_entry = yaml.safe_load(effective.yaml(subscription_only=True))
    effective_entry["preset"] = []
    for kind, text in profiles.items():
        overlay(effective_entry, profile_options(kind, text))
    return effective_entry


def snapshot(document, config, request):
    entries = flatten(document, config)
    names = request["names"] or list(entries)
    profiles = request["profiles"]
    unknown = set(names) - entries.keys()
    if not names or unknown:
        raise ValueError("Choose existing subscriptions: " + ", ".join(sorted(unknown)))

    chosen = {name: entry for name, entry in entries.items() if name in names}
    if any(name in profiles for name in chosen):
        # Materialize inherited settings before replacing profile fields, and
        # avoid applying file-level presets again when the snapshot is loaded.
        for name, entry in chosen.items():
            chosen[name] = with_profiles(config, name, entry, profiles.get(name, {}))
        subset = dict(chosen)
        config.presets.dict.pop(FILE_PRESET_APPLY_KEY, None)
    else:
        subset = {}
        if FILE_PRESET_APPLY_KEY in document:
            subset[FILE_PRESET_APPLY_KEY] = document[FILE_PRESET_APPLY_KEY]
        for name, entry in chosen.items():
            entry = dict(entry)
            if FILE_PRESET_APPLY_KEY in subset:
                entry["preset"] = entry["preset"][:-1]
            subset[name] = entry

    if flatten(subset, config) != chosen:
        raise ValueError("The selected names cannot be exported without changing their presets.")

    for name, entry in chosen.items():
        Subscription.from_dict(config=config, preset_name=name, preset_dict=entry)

    return yaml.safe_dump(subset, sort_keys=False, allow_unicode=True)


def splice(raw, start, end, text):
    # PyYAML marks count Unicode characters, while the caller edits UTF-8 bytes.
    return {"start": len(raw[:start].encode()), "end": len(raw[:end].encode()), "text": text}


def append_patch(raw, entry):
    node = yaml.compose(raw)
    newline = "\r\n" if "\r\n" in raw else "\n"
    definition = yaml.safe_dump(entry, sort_keys=False, allow_unicode=True, line_break=newline)
    if isinstance(node, yaml.MappingNode) and node.flow_style and not node.value:
        return splice(raw, node.start_mark.index, node.end_mark.index, definition.rstrip("\r\n"))
    if not isinstance(node, yaml.MappingNode) or node.flow_style:
        raise ValueError("Adding subscriptions requires a block-style YAML mapping.")
    end = next(event for event in yaml.parse(raw) if isinstance(event, yaml.DocumentEndEvent))
    index = end.start_mark.index if end.explicit else len(raw)
    return splice(raw, index, index, newline + definition)


def profile_delta(base, changes, resolved=None, prefix=""):
    resolved = resolved or {}
    delta = {}
    for key, value in changes.items():
        previous = base.get(key)
        path = f"{prefix}.{key}" if prefix else key
        if (previous == value and key in base) or (key in resolved and resolved[key] == value):
            continue
        if isinstance(value, dict) and (isinstance(previous, dict) or isinstance(resolved.get(key), dict)):
            value = profile_delta(
                previous if isinstance(previous, dict) else {},
                value,
                resolved.get(key) if isinstance(resolved.get(key), dict) else {},
                path,
            )
            if not value:
                continue
        if isinstance(previous, list) and isinstance(value, list):
            if previous != value[:len(previous)]:
                raise ValueError(f"The profile would replace the inherited list {path}. ytdl-sub appends YAML list overrides.")
            value = value[len(previous):]
        delta[key] = value
    return delta


def subscription_groups(node, config, category, trail=(), indents=()):
    if not isinstance(node, yaml.MappingNode) or node.flow_style:
        return
    for key, child in node.value:
        if not isinstance(key, yaml.ScalarNode) or key.value.startswith(("~", "+")):
            continue
        parts = [part.strip() for part in key.value.split("|")]
        if not all(part.startswith("=") or part in config.presets.keys for part in parts):
            continue
        if not isinstance(child, yaml.MappingNode) or child.flow_style:
            continue
        if child.start_mark.index < key.end_mark.index:
            continue
        child_trail = (*trail, key.value)
        child_indents = (*indents, *(part[1:].strip() for part in parts if part.startswith("=")))
        if child.value and (child_indents[0] if child_indents else "Uncategorized") == category:
            yield child_trail, child
        yield from subscription_groups(child, config, category, child_trail, child_indents)


def grouped_source(raw, node, name, definition):
    newline = "\r\n" if "\r\n" in raw else "\n"
    if isinstance(definition, str):
        lines = [f"{json.dumps(name, ensure_ascii=False)}: {json.dumps(definition, ensure_ascii=False)}"]
    else:
        lines = yaml.safe_dump({name: definition}, sort_keys=False, allow_unicode=True).splitlines()
    last = yaml_line_end(raw, node)
    indent = " " * node.value[0][0].start_mark.column
    separator = newline if last and raw[last - 1] != "\n" else ""
    block = separator + "".join(indent + line + newline for line in lines)
    return splice(raw, last, last, block)


def yaml_line_end(raw, node):
    last = max(
        token.end_mark.index
        for token in yaml.scan(raw)
        if node.start_mark.index <= token.start_mark.index < token.end_mark.index <= node.end_mark.index
    )
    if last == 0 or raw[last - 1] != "\n":
        end_of_line = raw.find("\n", last)
        last = len(raw) if end_of_line == -1 else end_of_line + 1
    return last


def source_overrides(url):
    return {
        "subscription_value": url,
        "subscription_value_0": url,
        "subscription_array": ScriptUtils.to_script([url]),
    }


def grouped_addition(raw, document, config, entries, name, url, category, profiles, changes):
    for trail, node in subscription_groups(yaml.compose(raw), config, category):
        leaf = {name: url}
        probe = leaf
        for key in reversed(trail):
            probe = {key: probe}
        if FILE_PRESET_APPLY_KEY in document:
            probe[FILE_PRESET_APPLY_KEY] = document[FILE_PRESET_APPLY_KEY]
        try:
            entry = flatten(probe, config)[name]
            subscription = Subscription.from_dict(config=config, preset_name=name, preset_dict=entry)
            merged = yaml.safe_load(subscription.as_yaml())["presets"][name]
            resolved = yaml.safe_load(subscription.resolved_yaml())
            input_options, output_options = subscription_settings(merged, resolved)
            delta = profile_delta(merged, changes, dict(input_options, **output_options))
            matches = sum(
                candidate["kind"] in profiles
                and yaml.safe_load(candidate["settings"]) == profiles[candidate["kind"]]
                for candidate in profile_candidates(input_options, output_options)
            )
            definition = {"overrides": source_overrides(url), **delta} if delta else url
            leaf[name] = definition
            expected = dict(entries, **{name: flatten(probe, config)[name]})
            yield {
                **grouped_source(raw, node, name, definition),
                "rank": [0, int(bool(delta)), -matches, len(delta), -len(node.value)],
                "fingerprint": entries_fingerprint(document, expected),
            }
        except Exception:
            # Some groups require custom per-source settings. Try another group.
            continue


def append_subscription(raw, config_path, request):
    document = yaml.safe_load(raw)
    if not isinstance(document, dict):
        raise ValueError("The subscriptions file must contain a YAML mapping.")
    name, url = request["name"], request["url"]
    config = load_config(config_path)
    entries = flatten(document, config)
    if any(name.casefold() == key.casefold() for key in (*document, *entries, *config.presets.keys)):
        raise ValueError(f"A subscription or preset named {name!r} already exists.")

    category = request["category"]
    profiles = {
        kind: profile_options(kind, text) for kind, text in request["profiles"].items()
    }
    changes = {}
    for options in profiles.values():
        overlay(changes, options)
    candidates = list(grouped_addition(raw, document, config, entries, name, url, category, profiles, changes))
    try:
        candidates.append(flat_addition(raw, document, config, entries, name, url, category, changes))
    except ValueError:
        if not candidates:
            raise
    return {"name": name, "url": url, "candidates": candidates}


def flat_addition(raw, document, config, entries, name, url, category, changes):
    chains = Counter(
        tuple(preset for preset in entry["preset"] if preset != FILE_PRESET_APPLY_KEY)
        for entry in entries.values()
        if entry.get("overrides", {}).get("subscription_indent_1") == category
        or (category == "Uncategorized" and not entry.get("overrides", {}).get("subscription_indent_1"))
    )
    if not chains:
        raise ValueError("Choose a category defined in the subscriptions file.")
    entry = {
        "preset": list(chains.most_common(1)[0][0]),
        "overrides": {
            "subscription_indent_1": category,
            **source_overrides(url),
        },
    }
    has_global = FILE_PRESET_APPLY_KEY in document
    parents = entry["preset"] + ([FILE_PRESET_APPLY_KEY] if has_global else [])
    baseline = Preset.from_dict(config=config, preset_name=name, preset_dict=dict(entry, preset=parents))
    merged = yaml.safe_load(baseline.yaml(subscription_only=True))
    overlay(entry, profile_delta(merged, changes))
    probe = {name: entry}
    if has_global:
        probe[FILE_PRESET_APPLY_KEY] = document[FILE_PRESET_APPLY_KEY]
    expected = dict(entries, **{name: flatten(probe, config)[name]})
    return {
        **append_patch(raw, {name: entry}),
        "rank": [1, 0, 0, 0, 0],
        "fingerprint": entries_fingerprint(document, expected),
    }


def deletion_paths(node, name, ancestors=()):
    if not isinstance(node, yaml.MappingNode) or node.flow_style:
        return
    for key, value in node.value:
        if (
            not isinstance(key, yaml.ScalarNode)
            or key.value == FILE_PRESET_APPLY_KEY
            or value.start_mark.index < key.end_mark.index
        ):
            continue
        path = (*ancestors, (node, key, value))
        leaf_name = key.value
        if isinstance(value, yaml.MappingNode) and leaf_name.startswith(("~", "+")):
            leaf_name = leaf_name[1:].lstrip()
        if leaf_name == name:
            yield path
        yield from deletion_paths(value, name, path)


def remove_subscription(raw, config_path, request):
    name = request["name"]
    document = yaml.safe_load(raw)
    if not isinstance(document, dict):
        raise ValueError("The subscriptions file must contain a YAML mapping.")
    entries = flatten(document, load_config(config_path))
    if name not in entries:
        raise ValueError("That subscription no longer exists.")
    del entries[name]
    node = yaml.compose(raw)
    newline = "\r\n" if "\r\n" in raw else "\n"
    candidates = []
    fingerprint = entries_fingerprint(document, entries)
    for path in deletion_paths(node, name):
        index = len(path) - 1
        while index > 0 and len(path[index][0].value) == 1:
            index -= 1
        parent, key, value = path[index]
        start = raw.rfind("\n", 0, key.start_mark.index) + 1
        end = yaml_line_end(raw, value)
        replacement = "{}" + newline if parent is node and len(node.value) == 1 else ""
        candidates.append({**splice(raw, start, end, replacement), "fingerprint": fingerprint})
    return {"name": name, "candidates": candidates}


ARCHIVE_OPTIONS = ("download_archive_name", "migrated_download_archive_name")


def archive_names(subscription):
    options = subscription.output_options
    return {
        key: subscription.overrides.apply_formatter(value)
        for key in ARCHIVE_OPTIONS
        if (value := getattr(options, key)) is not None
    }


def rename_signature(subscription):
    resolved = yaml.safe_load(subscription.resolved_yaml())
    output = resolved.get("output_options", {})
    output_paths = {
        key: output.get(key)
        for key in ("output_directory", "file_name", "thumbnail_name", "info_json_name", "maintain_download_archive")
    }
    plugin_paths = {
        plugin: resolved.get(plugin, {}).get(key)
        for plugin, key in (
            ("nfo_tags", "nfo_name"),
            ("output_directory_nfo_tags", "nfo_name"),
            ("subtitles", "subtitles_name"),
        )
    }
    return subscription.output_directory, archive_names(subscription), output_paths, plugin_paths, resolved["download"]


def rename_subscription(raw, config_path, request):
    old, new = request["name"], request["new_name"]
    document = yaml.safe_load(raw)
    if not isinstance(document, dict):
        raise ValueError("The subscriptions file must contain a YAML mapping.")
    config = load_config(config_path)
    entries = flatten(document, config)
    if old not in entries:
        raise ValueError("That subscription no longer exists.")
    if old == new:
        return {"name": old, "candidates": [], "unchanged": True}
    if any(name.casefold() == new.casefold() for name in (*entries, *config.presets.keys) if name != old):
        raise ValueError(f"A subscription or preset named {new!r} already exists.")

    before = Subscription.from_dict(config=config, preset_name=old, preset_dict=entries[old])
    expected_entry = yaml.safe_load(yaml.safe_dump(entries[old], sort_keys=False))
    after = Subscription.from_dict(config=config, preset_name=new, preset_dict=expected_entry)
    renamed_archives = archive_names(after)
    changes = {key: name for key, name in archive_names(before).items() if renamed_archives.get(key) != name}
    if changes:
        overlay(expected_entry, {"output_options": changes})
        after = Subscription.from_dict(config=config, preset_name=new, preset_dict=expected_entry)
    if rename_signature(before) != rename_signature(after):
        raise ValueError("Renaming would change the subscription source, output paths, or archive.")
    if profiles := request.get("profiles"):
        old_effective, new_effective = (
            Subscription.from_dict(config=config, preset_name=name, preset_dict=with_profiles(config, name, entry, profiles))
            for name, entry in ((old, entries[old]), (new, expected_entry))
        )
        if rename_signature(old_effective) != rename_signature(new_effective):
            raise ValueError("Renaming would change the source, output paths, or archive with the assigned profiles.")

    expected = {new if name == old else name: expected_entry if name == old else entry
                for name, entry in entries.items()}
    fingerprint = entries_fingerprint(document, expected)
    candidates = []
    newline = "\r\n" if "\r\n" in raw else "\n"
    for path in deletion_paths(yaml.compose(raw), old):
        _, key, value = path[-1]
        start, end = key.start_mark.index, key.end_mark.index
        prefix = key.value[:-len(old)] if key.value.startswith(("~", "+")) else ""
        replacement = json.dumps(prefix + new, ensure_ascii=False)
        if changes:
            definition = yaml.safe_load(raw)
            for _, path_key, _ in path:
                definition = definition[path_key.value]
            if not isinstance(definition, dict):
                definition = {"overrides": dict(entries[old]["overrides"])}
            overlay(definition, {"output_options": changes})
            block = yaml.safe_dump({prefix + new: definition}, sort_keys=False, allow_unicode=True).splitlines()
            replacement = newline.join(
                line if index == 0 else " " * key.start_mark.column + line
                for index, line in enumerate(block)
            ) + newline
            end = yaml_line_end(raw, value)
        candidates.append({**splice(raw, start, end, replacement), "fingerprint": fingerprint})
    return {"name": new, "candidates": candidates}


class FingerprintDumper(yaml.SafeDumper):
    def ignore_aliases(self, data):
        return True


def entries_fingerprint(document, entries):
    import hashlib

    # New subscriptions may be inserted into an existing group, before later subscriptions.
    # Compare the definitions independently of that insertion point.
    signature = [document.get(FILE_PRESET_APPLY_KEY), sorted(entries.items())]
    return hashlib.sha256(yaml.dump(signature, Dumper=FingerprintDumper, sort_keys=True).encode()).hexdigest()


def document_fingerprint(document, config_path):
    import hashlib

    entries = flatten(document, load_config(config_path))
    signature = {
        "global": document.get(FILE_PRESET_APPLY_KEY),
        # Preserve execution order as well as the flattened definition of each subscription.
        "entries": list(entries.items()),
    }
    config_file = Path(config_path or "config.yaml")
    config_bytes = config_file.read_bytes() if config_file.is_file() else b""
    contents = yaml.dump(signature, Dumper=FingerprintDumper, sort_keys=False).encode()
    return hashlib.sha256(hashlib.sha256(config_bytes).digest() + contents).hexdigest()


def normalization_sections(raw, config_path):
    document = yaml.safe_load(raw)
    if not isinstance(document, dict):
        raise ValueError("The subscriptions file must contain a YAML mapping.")
    sections = {}
    has_global = FILE_PRESET_APPLY_KEY in document
    if has_global:
        sections[FILE_PRESET_APPLY_KEY] = document[FILE_PRESET_APPLY_KEY]
    for name, entry in flatten(document, load_config(config_path)).items():
        entry = dict(entry)
        if has_global:
            entry["preset"] = entry["preset"][:-1]
        sections[name] = entry
    return {
        "global": yaml.safe_dump({FILE_PRESET_APPLY_KEY: sections.pop(FILE_PRESET_APPLY_KEY)},
                                 sort_keys=False, allow_unicode=True) if has_global else None,
        "entries": [
            yaml.safe_dump({name: entry}, sort_keys=False, allow_unicode=True)
            for name, entry in sections.items()
        ],
        "fingerprint": document_fingerprint(document, config_path),
    }


def validate_edit(path, config_path, request):
    if (expected := request.get("fingerprint")) and document_fingerprint(load_yaml(path), config_path) != expected:
        raise ValueError("Normalization would change subscription definitions, execution order, or presets.")
    if expected := request.get("entries_fingerprint"):
        document = load_yaml(path)
        if entries_fingerprint(document, flatten(document, load_config(config_path))) != expected:
            raise ValueError("This edit would change other subscriptions or their presets.")
    validated = Subscription.from_file_path(config=load_config(config_path), subscription_path=path)
    if url := request.get("url"):
        added = next(subscription for subscription in validated if subscription.name == request["name"])
        sources = yaml.safe_load(added.resolved_yaml()).get("download", [])
        if not any(url in (value if isinstance(value, list) else [value]) for value in (item["url"] for item in sources)):
            raise ValueError("The category's presets do not use the supplied URL.")


def export_target(subscription):
    resolved = yaml.safe_load(subscription.resolved_yaml())
    overrides = resolved.get("overrides", {})
    target = overrides.get("web_youtube_tv_library")
    if not isinstance(target, str) or not target or "tv_show_by_date_season_ordering" not in overrides:
        return None
    sources = {
        url for download in resolved.get("download", [])
        for url in (download["url"] if isinstance(download["url"], list) else [download["url"]])
    }
    if len(sources) != 1:
        return None
    url = urlsplit(next(iter(sources)))
    if url.hostname not in {"www.youtube.com", "youtube.com", "m.youtube.com"}:
        return None
    playlist = parse_qs(url.query).get("list", [None])[0] if url.path == "/playlist" else None
    if not playlist and not url.path.startswith(("/@", "/channel/", "/c/", "/user/")):
        return None
    root = Path(subscription.output_directory).resolve()
    in_place = target == "."
    library = (root / target).resolve()
    if not library.is_relative_to(root) or (library == root and not in_place):
        raise ValueError("Use '.' to keep the existing show folders or specify a subdirectory within the download output.")
    names = archive_names(subscription)
    archive = root / names.get("migrated_download_archive_name", names["download_archive_name"])
    if not archive.resolve().is_relative_to(root) or archive.is_symlink():
        raise ValueError("The download archive must be a regular file within the output directory.")
    return root, library, playlist, archive, in_place


def channel_short_ids(subscription, channel):
    import shutil
    from yt_dlp import YoutubeDL
    from yt_dlp.utils import DownloadError

    configured = subscription.get_ytdl_options(plugins=[], dry_run=True).metadata_builder().to_dict()
    options = {name: configured[name] for name in (
        "cookiefile", "cookiesfrombrowser", "proxy", "source_address", "socket_timeout",
        "http_headers", "extractor_args", "impersonate",
    ) if name in configured}
    options.update(quiet=True, no_warnings=True, extract_flat=True, lazy_playlist=True, skip_download=True)
    with tempfile.TemporaryDirectory() as directory:
        if options.get("cookiefile"):
            temporary = Path(directory) / "cookies.txt"
            shutil.copyfile(options["cookiefile"], temporary)
            options["cookiefile"] = str(temporary)
        try:
            with YoutubeDL(options) as downloader:
                tab = downloader.extract_info(f"https://www.youtube.com/channel/{channel}/shorts", download=False)
                return {
                    item["id"]
                    for item in tab["entries"]
                    if item and re.fullmatch(r"[A-Za-z0-9_-]{11}", item.get("id") or "")
                }
        except DownloadError as error:
            if "does not have a shorts tab" in str(error).lower():
                return set()
            raise ValueError(f"Could not check the Shorts tab for {channel}.") from None


def media_targets(path, config_path, request):
    match = request.get("name_filter")
    subscriptions = Subscription.from_file_path(
        config=load_config(config_path), subscription_path=path,
        subscription_matches=[match] if match else None,
    )
    targets = []
    for subscription in subscriptions:
        if target := export_target(subscription):
            root, library, playlist, archive, in_place = target
            targets.append({
                "name": subscription.name, "root": str(root), "library": str(library),
                "playlist": playlist, "archive": str(archive), "in_place": in_place,
                "files": {key: sorted(item.file_names) for key, item in
                          subscription.download_archive.mapping.entry_mappings.items()},
            })
    return targets


def shorts_for_subscription(path, config_path, request):
    name = request["name"]
    subscriptions = Subscription.from_file_path(
        config=load_config(config_path), subscription_path=path, subscription_matches=[name],
    )
    subscription = next(item for item in subscriptions if item.name == name)
    return sorted({video for owner in request["owners"] for video in channel_short_ids(subscription, owner)})


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("path")
    parser.add_argument("config", nargs="?")
    parser.add_argument("--snapshot", action="store_true")
    parser.add_argument("--validate-edit", action="store_true")
    parser.add_argument("--normalize-sections", action="store_true")
    parser.add_argument("--check-profile", action="store_true")
    parser.add_argument("--add-subscription", action="store_true")
    parser.add_argument("--delete-subscription", action="store_true")
    parser.add_argument("--rename-subscription", action="store_true")
    parser.add_argument("--media-targets", action="store_true")
    parser.add_argument("--channel-shorts", action="store_true")
    args = parser.parse_args()
    if args.media_targets or args.channel_shorts:
        try:
            with redirect_stdout(sys.stderr):
                read = media_targets if args.media_targets else shorts_for_subscription
                result = read(args.path, args.config, json.load(sys.stdin))
        except Exception as error:
            print(str(error), file=sys.stderr)
            return 3
        print(json.dumps(result))
        return 0
    if args.add_subscription or args.delete_subscription or args.rename_subscription or args.validate_edit or args.normalize_sections:
        try:
            with redirect_stdout(sys.stderr):
                request = json.load(sys.stdin)
                if args.validate_edit:
                    validate_edit(args.path, args.config, request)
                    result = None
                elif args.normalize_sections:
                    result = normalization_sections(request["yaml"], args.config)
                else:
                    edit = next(edit for enabled, edit in (
                        (args.add_subscription, append_subscription),
                        (args.delete_subscription, remove_subscription),
                        (args.rename_subscription, rename_subscription),
                    ) if enabled)
                    result = edit(request.pop("yaml"), args.config, request)
        except Exception as error:
            print(str(error), file=sys.stderr)
            return 3
        print(json.dumps(result))
        return 0
    if args.check_profile:
        try:
            profile = json.load(sys.stdin)
            profile_options(profile["kind"], profile["text"])
        except (KeyError, ValueError, yaml.YAMLError) as error:
            print(str(error), file=sys.stderr)
            return 3
        return 0
    try:
        document = load_yaml(args.path)
    except Exception as error:
        print(str(error), file=sys.stderr)
        return 2

    try:
        with redirect_stdout(sys.stderr):
            if args.snapshot:
                result = snapshot(document, load_config(args.config), json.load(sys.stdin))
            else:
                result = catalog(document, args.config, args.path)
    except Exception as error:
        print(str(error), file=sys.stderr)
        return 3

    print(result)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
