"""Inspect or prepare subscriptions using the installed ytdl-sub version."""

import argparse
import fcntl
import json
import os
import re
import stat
import sys
import tempfile
from collections import Counter
from contextlib import redirect_stdout
from pathlib import Path
from urllib.parse import parse_qs, unquote, urlencode, urlsplit, urlunsplit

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


def channel_artwork(subscription, resolved, sources):
    if not any(
        urlsplit(url).hostname in {"youtube.com", "www.youtube.com", "m.youtube.com", "youtu.be"}
        for url in sources
    ):
        return None
    avatar = resolved.get("overrides", {}).get("avatar_uncropped_thumbnail_file_name")
    if not isinstance(avatar, str) or not avatar:
        return None
    template = Path(avatar)
    if template.is_absolute() or ".." in template.parts or "{" in template.name:
        return None
    directory = Path(subscription.output_directory).resolve()

    def existing(relative):
        path = (directory / relative).resolve()
        if path.is_relative_to(directory) and path.is_file():
            return {"directory": str(directory), "path": str(path)}
        return None

    if "{" not in avatar:
        return existing(template)

    depth = len(template.parts) - 1
    seen = set()
    mappings = subscription.download_archive.mapping.entry_mappings.values()
    for mapping in sorted(mappings, key=lambda item: item.upload_date, reverse=True):
        for file_name in sorted(mapping.file_names):
            path = Path(file_name)
            if path.is_absolute() or ".." in path.parts:
                continue
            parent = Path(*path.parts[:depth])
            if len(path.parts) <= depth or parent in seen:
                continue
            seen.add(parent)
            if found := existing(parent / template.name):
                return found

    # Recent-only runs can empty an archive while leaving its channel poster.
    if depth == 1 and re.fullmatch(
        r"\{\s*channel\s*\}\s*\[\{\s*channel_id\s*\}\]", template.parts[0]
    ):
        matches = []
        for path in directory.iterdir():
            name, separator, channel_id = path.name.rpartition(" [")
            if (
                separator
                and name.casefold() == subscription.name.casefold()
                and re.fullmatch(r"UC[A-Za-z0-9_-]{22}\]", channel_id)
                and (found := existing(Path(path.name) / template.name))
            ):
                matches.append(found)
        if len(matches) == 1:
            return matches[0]
    return None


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
        try:
            artwork = channel_artwork(subscription, resolved, urls)
        except (OSError, RuntimeError, ValueError):
            artwork = None
        yield {
            "name": subscription.name,
            "category": str(resolved.get("overrides", {}).get("subscription_indent_1") or "Uncategorized"),
            "sources": urls,
            "artwork": artwork,
            "output_directory": subscription.output_directory,
            "archive_entries": subscription.download_archive.num_entries,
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


def youtube_subscription(value):
    url = urlsplit(value.strip())
    if (
        url.scheme not in {"http", "https"}
        or url.hostname not in {"youtube.com", "www.youtube.com", "m.youtube.com", "youtu.be"}
        or url.username or url.password or url.port not in {None, 443, 80}
    ):
        raise ValueError("Enter a YouTube channel or playlist URL.")

    playlist = parse_qs(url.query).get("list", [])
    if playlist and (url.path in {"/playlist", "/watch"} or url.hostname == "youtu.be"):
        if len(playlist) != 1 or not re.fullmatch(r"[A-Za-z0-9_-]{2,100}", playlist[0]):
            raise ValueError("The YouTube playlist ID is invalid.")
        return f"Playlist {playlist[0]}", "https://www.youtube.com/playlist?" + urlencode({"list": playlist[0]})

    parts = unquote(url.path).strip("/").split("/")
    if url.hostname != "youtu.be" and parts[0].startswith("@"):
        name, tabs = parts[0][1:], parts[1:]
    elif url.hostname != "youtu.be" and len(parts) >= 2 and parts[0] in {"channel", "c", "user"}:
        name, tabs = parts[1], parts[2:]
    else:
        raise ValueError("Enter a YouTube channel or playlist URL.")
    if not re.fullmatch(r"[\w.-]{1,100}", name) or tabs not in (
        [], ["videos"], ["shorts"], ["streams"], ["playlists"], ["featured"]
    ):
        raise ValueError("The YouTube channel URL is invalid.")
    return name, urlunsplit(("https", "www.youtube.com", url.path.rstrip("/"), "", ""))


def yaml_append(raw, entry):
    node = yaml.compose(raw)
    if not isinstance(node, yaml.MappingNode) or node.flow_style:
        raise ValueError("Adding subscriptions requires a block-style YAML mapping.")
    end = next(event for event in yaml.parse(raw) if isinstance(event, yaml.DocumentEndEvent))
    index = end.start_mark.index if end.explicit else len(raw)
    newline = "\r\n" if "\r\n" in raw else "\n"
    definition = yaml.safe_dump(entry, sort_keys=False, allow_unicode=True, line_break=newline)
    return raw[:index] + newline + definition + raw[index:]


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
    return raw[:last] + block + raw[last:]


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
    ranked = []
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
            comparable = dict(input_options, **output_options)
            delta = profile_delta(merged, changes, comparable)
            matches = sum(
                candidate["kind"] in profiles
                and yaml.safe_load(candidate["settings"]) == profiles[candidate["kind"]]
                for candidate in profile_candidates(input_options, output_options)
            )
            definition = {"overrides": source_overrides(url), **delta} if delta else url
            updated = grouped_source(raw, node, name, definition)
            checked = flatten(yaml.safe_load(updated), config)
            leaf[name] = definition
            if not exactly_added(entries, checked, name) or checked[name] != flatten(probe, config)[name]:
                continue
            ranked.append((bool(delta), -matches, len(delta), -len(node.value), updated))
        except Exception:
            # Some groups require custom per-source settings. Try another group.
            continue
    return min(ranked)[-1] if ranked else None


def exactly_added(entries, checked, name):
    return set(checked) == set(entries) | {name} and all(
        checked[key] == value for key, value in entries.items()
    )


def edit_subscriptions(path, config_path, request, edit):
    source = Path(path)
    directory = os.open(source.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(directory, fcntl.LOCK_EX)
        if source.is_symlink() or not source.is_file():
            raise ValueError("The subscription path must be a regular YAML file.")
        return edit(source, config_path, request)
    finally:
        os.close(directory)


def validate_subscription_name(name):
    if (
        not name or len(name) > 100
        or name.startswith(("~", "+", "="))
        or name in {".", ".."}
        or any(ord(char) < 32 or char in '<>:"/\\|?*\x7f' for char in name)
    ):
        raise ValueError("Use a subscription name of up to 100 characters without path separators or reserved symbols.")


def append_subscription(source, config_path, request):
    original = source.read_bytes()
    raw = original.decode("utf-8")
    document = yaml.safe_load(raw)
    if not isinstance(document, dict):
        raise ValueError("The subscriptions file must contain a YAML mapping.")
    name, url = youtube_subscription(request["url"])
    custom_name = request.get("name", "").strip()
    if custom_name:
        validate_subscription_name(custom_name)
        name = custom_name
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
    updated = grouped_addition(raw, document, config, entries, name, url, category, profiles, changes)
    if updated is None:
        updated = flat_addition(raw, document, config, entries, name, url, category, changes)

    checked = flatten(yaml.safe_load(updated), load_config(config_path))
    if not exactly_added(entries, checked, name):
        raise ValueError("Adding this subscription would change existing subscriptions.")

    return save_subscription(source, config_path, name, url, original, updated)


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
    parents = entry["preset"] + ([FILE_PRESET_APPLY_KEY] if FILE_PRESET_APPLY_KEY in document else [])
    baseline = Preset.from_dict(config=config, preset_name=name, preset_dict=dict(entry, preset=parents))
    merged = yaml.safe_load(baseline.yaml(subscription_only=True))
    overlay(entry, profile_delta(merged, changes))
    return yaml_append(raw, {name: entry})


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


def remove_subscription(source, config_path, request):
    name = request["name"]
    original = source.read_bytes()
    raw = original.decode("utf-8")
    document = yaml.safe_load(raw)
    if not isinstance(document, dict):
        raise ValueError("The subscriptions file must contain a YAML mapping.")
    entries = flatten(document, load_config(config_path))
    if name not in entries:
        raise ValueError("That subscription no longer exists.")
    del entries[name]
    node = yaml.compose(raw)
    newline = "\r\n" if "\r\n" in raw else "\n"
    for path in deletion_paths(node, name):
        # Removing the last item from a group also removes its empty group.
        index = len(path) - 1
        while index > 0 and len(path[index][0].value) == 1:
            index -= 1
        parent, key, value = path[index]
        start = raw.rfind("\n", 0, key.start_mark.index) + 1
        end = yaml_line_end(raw, value)
        replacement = "{}" + newline if parent is node and len(node.value) == 1 else ""
        updated = raw[:start] + replacement + raw[end:]
        try:
            checked = flatten(yaml.safe_load(updated), load_config(config_path))
        except Exception:
            continue
        if checked == entries:
            return save_subscription(source, config_path, name, None, original, updated)
    raise ValueError("The subscription could not be removed without changing other YAML entries.")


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


def rename_subscription(source, config_path, request):
    old, new = request["name"], request["new_name"]
    validate_subscription_name(new)
    original = source.read_bytes()
    raw = original.decode("utf-8")
    document = yaml.safe_load(raw)
    if not isinstance(document, dict):
        raise ValueError("The subscriptions file must contain a YAML mapping.")
    config = load_config(config_path)
    entries = flatten(document, config)
    if old not in entries:
        raise ValueError("That subscription no longer exists.")
    if old == new:
        return old
    if any(name.casefold() == new.casefold() for name in (*entries, *config.presets.keys) if name != old):
        raise ValueError(f"A subscription or preset named {new!r} already exists.")

    before = Subscription.from_dict(config=config, preset_name=old, preset_dict=entries[old])
    expected = {name: entry for name, entry in entries.items() if name != old}
    archives = archive_names(before)
    newline = "\r\n" if "\r\n" in raw else "\n"
    for path in deletion_paths(yaml.compose(raw), old):
        _, key, value = path[-1]
        start, end = key.start_mark.index, key.end_mark.index
        prefix = key.value[:-len(old)] if key.value.startswith(("~", "+")) else ""
        replacement = json.dumps(prefix + new, ensure_ascii=False)
        updated = raw[:start] + replacement + raw[end:]
        checked = flatten(yaml.safe_load(updated), config)
        if checked != dict(expected, **{new: entries[old]}):
            continue
        after = Subscription.from_dict(config=config, preset_name=new, preset_dict=checked[new])
        renamed_archives = archive_names(after)
        changes = {key: name for key, name in archives.items() if renamed_archives.get(key) != name}
        if changes:
            definition = yaml.safe_load(raw)
            for _, path_key, _ in path:
                definition = definition[path_key.value]
            if not isinstance(definition, dict):
                definition = {"overrides": dict(entries[old]["overrides"])}
            overlay(definition, {"output_options": changes})
            expected_entry = yaml.safe_load(yaml.safe_dump(entries[old]))
            overlay(expected_entry, {"output_options": changes})
            block = yaml.safe_dump({prefix + new: definition}, sort_keys=False, allow_unicode=True).splitlines()
            updated = raw[:start] + newline.join(
                line if index == 0 else " " * key.start_mark.column + line
                for index, line in enumerate(block)
            ) + newline + raw[yaml_line_end(raw, value):]
            checked = flatten(yaml.safe_load(updated), config)
            if checked != dict(expected, **{new: expected_entry}):
                continue
            after = Subscription.from_dict(config=config, preset_name=new, preset_dict=checked[new])

        if rename_signature(before) != rename_signature(after):
            raise ValueError("Renaming would change the subscription source, output paths, or archive.")
        if profiles := request.get("profiles"):
            old_effective, new_effective = (
                Subscription.from_dict(config=config, preset_name=name, preset_dict=with_profiles(config, name, entry, profiles))
                for name, entry in ((old, entries[old]), (new, checked[new]))
            )
            if rename_signature(old_effective) != rename_signature(new_effective):
                raise ValueError("Renaming would change the source, output paths, or archive with the assigned profiles.")
        return save_subscription(source, config_path, new, None, original, updated)
    raise ValueError("The subscription could not be renamed without changing other YAML entries.")


def save_subscription(source, config_path, name, url, original, updated):
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(dir=source.parent, prefix=f".{source.name}-", delete=False) as pending:
            temporary = Path(pending.name)
            pending.write(updated.encode("utf-8"))
            pending.flush()
            os.fchmod(pending.fileno(), stat.S_IMODE(source.stat().st_mode))
            os.fsync(pending.fileno())
        validated = Subscription.from_file_path(config=load_config(config_path), subscription_path=temporary)
        if url is not None:
            added = next(subscription for subscription in validated if subscription.name == name)
            sources = yaml.safe_load(added.resolved_yaml()).get("download", [])
            if not any(url in (value if isinstance(value, list) else [value]) for value in (item["url"] for item in sources)):
                raise ValueError("The category's presets do not use the supplied URL.")
        if source.read_bytes() != original:
            raise ValueError("The subscription file changed. Reload the page and try again.")
        os.replace(temporary, source)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)
    return name


def prepare_export_database(database):
    database.executescript("""
        CREATE TABLE IF NOT EXISTS export_baseline (
            archive TEXT PRIMARY KEY, ignored_ids TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS export_folders (
            library TEXT NOT NULL, series TEXT NOT NULL, folder TEXT NOT NULL,
            PRIMARY KEY (library, series)
        );
        CREATE TABLE IF NOT EXISTS youtube_publications (
            series TEXT PRIMARY KEY, catalog TEXT NOT NULL
        );
    """)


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


def archived_videos(root, mappings, ignored, year=None):
    from datetime import date

    videos, issues = [], []
    for video_id, mapping in mappings.items():
        if video_id in ignored or not re.fullmatch(r"[A-Za-z0-9_-]{11}", video_id):
            continue
        files = [(root / value).resolve() for value in mapping.file_names]
        files = [file for file in files if file.is_relative_to(root) and file.is_file()]
        media = [file for file in files if file.suffix.lower() in {".mp4", ".mkv", ".webm", ".m4v"}]
        sidecars = [file for file in files if file.name.endswith(".info.json")]
        belongs_to_year = year is None or mapping.upload_date.startswith(str(year))
        try:
            if len(sidecars) != 1:
                raise ValueError("expected one archived info JSON file")
            metadata = json.loads(sidecars[0].read_text(encoding="utf-8"))
            uploaded = date.fromisoformat(metadata["upload_date"])
            belongs_to_year = year is None or uploaded.year == year
            if not belongs_to_year:
                continue
            if len(media) != 1:
                raise ValueError("expected one archived video")
            if metadata["id"] != video_id or not isinstance(metadata["title"], str):
                raise ValueError("the info JSON does not match the archive entry")
            videos.append((uploaded, video_id, metadata, media[0]))
        except (OSError, ValueError, KeyError, TypeError) as error:
            if belongs_to_year:
                issues.append(f"{video_id}: {error}")
    return sorted(videos, key=lambda video: (video[0], video[1])), issues


def export_identity(subscription, playlist, videos):
    metadata = videos[-1][2]
    series = playlist or metadata.get("channel_id")
    if not isinstance(series, str) or not re.fullmatch(r"[A-Za-z0-9_-]{10,100}", series):
        raise ValueError(f"No stable YouTube series ID for {subscription.name!r}")
    if not playlist and any(item[2].get("channel_id") != series for item in videos):
        raise ValueError(f"Multiple YouTube channels in {subscription.name!r}")
    title = (metadata.get("playlist_title") if playlist else metadata.get("channel")) or subscription.name
    return series, title


def export_folder(database, exporter, library, series, title):
    with database:
        database.execute(
            "INSERT OR IGNORE INTO export_folders VALUES (?, ?, ?)",
            (str(library), series, f"{exporter.safe_title(title)} [{series}]"),
        )
    folder, = database.execute(
        "SELECT folder FROM export_folders WHERE library = ? AND series = ?",
        (str(library), series),
    ).fetchone()
    return folder


def media_show_folder(database, exporter, root, library, series, title, videos, in_place):
    if not in_place:
        return library / export_folder(database, exporter, library, series, title)

    folders = set()
    for _, _, _, media in videos:
        folder = media.parent
        season = re.fullmatch(r"Season (\d{4})", folder.name)
        if season and re.match(rf"S{season[1]}E\d{{3,4}} - ", media.name):
            folder = folder.parent
        folders.add(folder)
    if len(folders) != 1:
        raise ValueError("The subscription's videos span multiple show folders. Resolve the archive paths before applying updates.")
    show, = folders
    if show == root or not show.is_relative_to(root):
        raise ValueError("Expected the archived videos to be in an existing show folder under the library root.")
    return show


def sync_directory(directory):
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def write_archive_json(path, payload):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as pending:
        temporary = Path(pending.name)
        try:
            if path.exists():
                os.fchmod(pending.fileno(), stat.S_IMODE(path.stat().st_mode))
            pending.write(json.dumps(payload, ensure_ascii=False, indent=2).encode() + b"\n")
            pending.flush()
            os.fsync(pending.fileno())
            os.replace(temporary, path)
            sync_directory(path.parent)
        finally:
            temporary.unlink(missing_ok=True)


def move_journal(archive):
    return archive.with_name(archive.name + ".web-move.json")


def finish_media_move(archive, root, library, clear=True):
    import hashlib

    journal = move_journal(archive)
    if not journal.exists():
        return
    pending = json.loads(journal.read_text(encoding="utf-8"))
    current = archive.read_bytes()
    if json.loads(current) != pending["updated"]:
        if hashlib.sha256(current).hexdigest() != pending["original"]:
            raise ValueError(f"Archive changed during a pending media move: {journal}")
        for old, new in pending["moves"]:
            source, destination = root / old, root / new
            if (
                not source.resolve().is_relative_to(root)
                or not destination.resolve().is_relative_to(library)
                or source.is_symlink() or destination.is_symlink()
            ):
                raise ValueError(f"Unsafe path in pending media move: {journal}")
            if source.exists():
                destination.parent.mkdir(parents=True, exist_ok=True)
                # Link and unlink avoids copying bytes and cannot replace an existing file.
                # If interrupted between the two operations, resume the same inode.
                if not destination.exists():
                    os.link(source, destination)
                if not destination.samefile(source):
                    raise ValueError(f"Conflicting path in pending media move: {destination}")
                sync_directory(destination.parent)
                source.unlink()
                sync_directory(source.parent)
            elif not destination.is_file():
                raise ValueError(f"Both paths are missing in pending media move: {source}")
        write_archive_json(archive, pending["updated"])
    if clear:
        journal.unlink()
        sync_directory(journal.parent)


def plan_media_moves(root, library, archive, show, videos, numbers):
    import hashlib

    original = archive.read_bytes()
    updated = json.loads(original)
    moves, items, issues = {}, [], []
    metadata_paths = set()
    for _, video_id, _, media in videos:
        year, _, stem = numbers[video_id]
        folder = show / f"Season {year}"
        names = updated[video_id]["file_names"]
        new_names = []
        for name in sorted(names):
            source = root / name
            if name.endswith(".info.json"):
                suffix = ".info.json"
            elif name.endswith("-thumb.jpg") or name.endswith("-thumb.webp"):
                suffix = source.suffix
            elif source.name.startswith(media.stem + "."):
                suffix = source.name[len(media.stem):]
            else:
                issues.append(f"Unrecognized archive sidecar: {source}")
                continue
            destination = folder / (stem + suffix)
            if (
                not source.resolve().is_relative_to(root)
                or not destination.resolve().is_relative_to(library)
                or source.is_symlink() or destination.is_symlink()
            ):
                issues.append(f"Unsafe media path: {source} → {destination}")
                continue
            new_name = str(destination.relative_to(root))
            new_names.append(new_name)
            if source == destination:
                if not source.is_file() and suffix != ".nfo":
                    issues.append(f"Missing archived file: {source}")
                continue
            if not source.is_file():
                issues.append(f"Missing archived file: {source}")
                continue
            if destination.exists() or new_name in moves.values() or (name in moves and moves[name] != new_name):
                issues.append(f"Conflicting destination: {destination}")
                continue
            ancestor = next(parent for parent in (destination.parent, *destination.parent.parents) if parent.exists())
            if source.stat().st_dev != ancestor.stat().st_dev:
                issues.append(f"Source and destination are on different filesystems: {source}")
                continue
            moves[name] = new_name
            items.append({"source": str(source), "destination": str(destination), "action": "Move and update archive path"})
        nfo = folder / (stem + ".nfo")
        new_names.append(str(nfo.relative_to(root)))
        for candidate in (library, show, folder):
            if candidate.is_symlink() or (candidate.exists() and not candidate.is_dir()):
                issues.append(f"Conflicting output directory: {candidate}")
        metadata_paths.update((show / "tvshow.nfo", folder / "season.nfo", nfo))
        updated[video_id]["file_names"] = sorted(set(new_names))

    for nfo in sorted(metadata_paths):
        if not nfo.resolve().is_relative_to(library) or nfo.is_symlink() or (nfo.exists() and not nfo.is_file()):
            issues.append(f"Conflicting NFO path: {nfo}")
    plan = {
        "library": str(show), "archive": str(archive), "files": items,
        "metadata": [f"{'Update' if nfo.is_file() else 'Create'} {nfo}" for nfo in sorted(metadata_paths)],
        "issues": list(dict.fromkeys(issues)), "approval": "",
    }
    journal = {
        "original": hashlib.sha256(original).hexdigest(),
        "updated": updated,
        "moves": list(moves.items()),
        "video_ids": [video_id for _, video_id, _, _ in videos],
    }
    return plan, journal


def apply_media_moves(archive, root, library, show, series, title, videos, database, exporter, journal):
    show.mkdir(parents=True, exist_ok=True)
    for artwork in ("poster.jpg", "fanart.jpg"):
        exporter.copy_asset(videos[0][3].parent / artwork, show / artwork)
    journal_path = move_journal(archive)
    write_archive_json(journal_path, journal)
    if "episode_assignments" in journal:
        apply_season_assignments(database, journal["episode_assignments"])
    finish_media_move(archive, root, library, clear=False)
    exporter.export_series(show, series, title, videos, database, copy_media=False)
    finish_media_move(archive, root, library)


def youtube_api_request(resource, key, **parameters):
    from urllib.error import HTTPError, URLError
    from urllib.request import Request, urlopen

    url = f"https://www.googleapis.com/youtube/v3/{resource}?{urlencode(parameters)}"
    request = Request(url, headers={"X-Goog-Api-Key": key})
    try:
        with urlopen(request, timeout=20) as response:
            return json.load(response)
    except HTTPError as error:
        # Keep Google error bodies and credentials out of the web console.
        raise ValueError(f"YouTube Data API request failed (HTTP {error.code}). Check the API key, quota, and source visibility.") from None
    except (URLError, TimeoutError, ValueError):
        raise ValueError("The YouTube Data API did not return usable publication metadata.") from None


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


def is_archived_short(metadata):
    return any(
        "/shorts/" in urlsplit(metadata.get(field) or "").path.rstrip("/") + "/"
        for field in ("original_url", "webpage_url", "playlist_webpage_url")
    )


def fetch_publication_catalog(series, playlist, key):
    from datetime import datetime, timezone

    channel_uploads = not playlist
    if channel_uploads:
        channels = youtube_api_request(
            "channels", key, part="contentDetails", id=series,
            fields="items(contentDetails/relatedPlaylists/uploads)",
        )
        items = channels.get("items", [])
        if len(items) != 1:
            raise ValueError(f"YouTube did not return an uploads playlist for {series}.")
        playlist = items[0]["contentDetails"]["relatedPlaylists"]["uploads"]

    entries, owners, tokens = {}, set(), set()
    parameters = {
        "part": "contentDetails,snippet",
        "playlistId": playlist,
        "maxResults": 50,
        "fields": "nextPageToken,items(contentDetails(videoId,videoPublishedAt),snippet(title,videoOwnerChannelId))",
    }
    while True:
        page = youtube_api_request("playlistItems", key, **parameters)
        for item in page.get("items", []):
            details = item.get("contentDetails", {})
            published = details.get("videoPublishedAt")
            video_id = details.get("videoId")
            if published and video_id and re.fullmatch(r"[A-Za-z0-9_-]{11}", video_id):
                instant = datetime.fromisoformat(published).astimezone(timezone.utc)
                snippet = item.get("snippet", {})
                entries[video_id] = (instant.isoformat(), snippet.get("title") or video_id)
                owner = series if channel_uploads else (snippet.get("videoOwnerChannelId") or "")
                if re.fullmatch(r"UC[A-Za-z0-9_-]{22}", owner):
                    owners.add(owner)
        token = page.get("nextPageToken")
        if not token:
            return entries, owners
        if token in tokens:
            raise ValueError("The YouTube Data API repeated a playlist page.")
        tokens.add(token)
        parameters["pageToken"] = token


def save_publication_catalog(database, series, catalog, shorts):
    with database:
        database.execute(
            """INSERT INTO youtube_publications (series, catalog) VALUES (?, ?)
               ON CONFLICT(series) DO UPDATE SET catalog = excluded.catalog""",
            (series, json.dumps({"videos": catalog, "shorts": sorted(shorts)}, sort_keys=True)),
        )


def publication_catalog(database, subscription, series, playlist, key, videos, refresh=False):
    cached = database.execute("SELECT catalog FROM youtube_publications WHERE series = ?", (series,)).fetchone()
    if cached and not refresh:
        data = json.loads(cached[0])
        if "videos" in data and "shorts" in data:
            catalog, shorts = data["videos"], set(data["shorts"])
            if all(video_id in catalog or video_id in shorts for _, video_id, _, _ in videos):
                return catalog, shorts
    catalog, owners = fetch_publication_catalog(series, playlist, key)
    shorts = set()
    for owner in sorted(owners):
        shorts.update(channel_short_ids(subscription, owner))
    shorts.intersection_update(catalog)
    shorts.update(video_id for _, video_id, entry, _ in videos if is_archived_short(entry))
    catalog = {video_id: item for video_id, item in catalog.items() if video_id not in shorts}
    save_publication_catalog(database, series, catalog, shorts)
    return catalog, shorts


def publication_videos(videos, catalog):
    from datetime import date

    missing = [video_id for _, video_id, _, _ in videos if video_id not in catalog]
    if missing:
        raise ValueError("YouTube did not provide publication dates for: " + ", ".join(missing))
    return [(date.fromisoformat(catalog[video_id][0][:10]), video_id, entry, media)
            for _, video_id, entry, media in videos]


def publication_ranks(catalog):
    years = {}
    for video_id, (published, _) in sorted(catalog.items(), key=lambda item: (item[1][0], item[0])):
        ranks = years.setdefault(int(published[:4]), {})
        ranks[video_id] = len(ranks) + 1
    return years


def reserve_publication_numbers(database, exporter, series, videos, catalog):
    current = exporter.reserve_numbers(database, series, [])
    ranks = publication_ranks(catalog)
    occupied = {(year, number) for year, number, _ in current.values()}
    with database:
        for published, video_id, entry, _ in videos:
            if video_id in current:
                continue
            year = published.year
            number = ranks[year][video_id]
            if (year, number) in occupied:
                # Never displace a number used by an earlier archive-based download.
                last_assigned = max(used for season, used in occupied if season == year)
                number = max(len(ranks[year]), last_assigned) + 1
                print(f"Publication rank is already assigned for {video_id}; using episode {number}. Preview renumbering to reconcile the season.")
            if number > 9999:
                raise ValueError(f"Season {year} has no available episode number.")
            stem = f"S{year}E{number:03d} - {exporter.safe_title(entry['title'])} [{video_id}]"
            database.execute("INSERT INTO episodes VALUES (?, ?, ?, ?, ?)", (series, video_id, year, number, stem))
            occupied.add((year, number))
            current[video_id] = (year, number, stem)
    return current


def publication_assignments(exporter, series, year, videos, catalog, current):
    original = {video_id: season for video_id, (season, _, _) in current.items()}
    for uploaded, video_id, _, _ in videos:
        original.setdefault(video_id, uploaded.year)
    published_years = {video_id: int(timestamp[:4]) for video_id, (timestamp, _) in catalog.items()}
    impacted = {year}
    # Both sides of a season move have to be ranked together to avoid duplicate numbers.
    while True:
        linked = {season for video_id, previous in original.items()
                  if (published := published_years.get(video_id)) is not None
                  and (previous in impacted or published in impacted)
                  for season in (previous, published)}
        if linked <= impacted:
            break
        impacted.update(linked)
    videos = [
        video for video in videos
        if original[video[1]] in impacted or published_years.get(video[1]) in impacted
    ]
    if not videos:
        raise ValueError(f"No archived videos were found for the publication update to season {year}.")
    videos = publication_videos(videos, catalog)
    ranks = publication_ranks(catalog)
    local = {video_id: (entry["title"], media) for _, video_id, entry, media in videos}
    rows, changes = [], []
    for season in sorted(impacted):
        ranking = ranks.get(season, {})
        occupied = set(ranking.values())
        for video_id, number in ranking.items():
            previous = current.get(video_id)
            title = local[video_id][0] if video_id in local else catalog[video_id][1]
            suffix = previous[2].partition(" - ")[2] if previous else f"{exporter.safe_title(title)} [{video_id}]"
            rows.append([video_id, season, number, f"S{season}E{number:03d} - {suffix}"])
            if video_id in local:
                old_season, old_number, _ = previous or (original[video_id], None, "")
                if old_number is None:
                    match = re.match(r"S(\d{4})E(\d{3,4}) - ", local[video_id][1].name)
                    if match:
                        old_season, old_number = map(int, match.groups())
                if (old_season, old_number) != (season, number):
                    changes.append({
                        "title": title, "before": f"S{old_season}E{old_number:03d}" if old_number else "Unassigned",
                        "after": number, "season": season,
                    })
        for video_id, (old_year, number, stem) in sorted(current.items(), key=lambda item: item[1][1]):
            if old_year != season or video_id in catalog:
                continue
            if number in occupied:
                number = max(occupied) + 1
                stem = f"S{season}E{number:03d} - {stem.partition(' - ')[2]}"
            rows.append([video_id, season, number, stem])
            occupied.add(number)
        if max(occupied, default=0) > 9999:
            raise ValueError(f"Season {season} has no available episode number.")
    return videos, {"series": series, "years": sorted(impacted), "publication_rows": rows}, changes


def apply_season_assignments(database, assignments):
    series = assignments["series"]
    if "publication_rows" in assignments:
        years = assignments["years"]
        rows = assignments["publication_rows"]
    else:
        years = [assignments["year"]]
        rows = [(video_id, years[0], number, stem) for video_id, number, stem in assignments["rows"]]
    with database:
        database.executemany("DELETE FROM episodes WHERE series = ? AND year = ?", ((series, year) for year in years))
        database.executemany(
            "INSERT INTO episodes (series, video_id, year, number, stem) VALUES (?, ?, ?, ?, ?)",
            ((series, video_id, year, number, stem) for video_id, year, number, stem in rows),
        )


def check_shared_renumbering(archive, root, video_ids):
    for other in root.glob(".ytdl-sub-*-download-archive.json"):
        if other == archive:
            continue
        if video_ids.intersection(json.loads(other.read_text(encoding="utf-8"))):
            raise ValueError(f"Another subscription archive references these uploads: {other.name}. Renumbering could invalidate its episode assignments.")


def media_update(path, config_path, state, approval, exporter, only=None, year=None):
    import hashlib
    import sqlite3
    from contextlib import closing

    config = load_config(config_path)
    subscription, = Subscription.from_file_path(config=config, subscription_path=path)
    target = export_target(subscription)
    plan = {"library": "", "archive": "", "files": [], "metadata": [], "issues": [], "approval": ""}
    if target is None:
        if approval is not None:
            raise ValueError("The effective settings changed. Preview the update again.")
        plan["issues"].append("This subscription has no supported YouTube TV layout.")
        return plan
    root, library, playlist, archive, in_place = target
    plan["library"] = str(library)
    plan["archive"] = str(archive)
    db_path = Path(state).resolve() / "episode-numbers.sqlite3"
    if move_journal(archive).exists():
        if approval != "resume":
            plan["issues"].append("A media move was interrupted. Resume it before previewing another update.")
            plan["approval"] = "resume"
            return plan
        journal = json.loads(move_journal(archive).read_text(encoding="utf-8"))
        if "episode_assignments" in journal:
            with closing(sqlite3.connect(db_path)) as database:
                apply_season_assignments(database, journal["episode_assignments"])
        finish_media_move(archive, root, library)
        # Re-open the archive and resume only the interrupted operation's episodes.
        only = set(journal["video_ids"])
        plan = media_update(path, config_path, state, None, exporter, only)
        if plan["approval"]:
            return media_update(path, config_path, state, plan["approval"], exporter, only)
        return plan
    if approval == "resume":
        raise ValueError("This move has already been recovered. Preview again.")
    key = os.environ.get("YTDL_WEB_YOUTUBE_API_KEY", "").strip()
    if year is not None and not key:
        raise ValueError("Set a YouTube Data API key in Settings to renumber episodes.")
    mappings = subscription.download_archive.mapping.entry_mappings
    ignored = set(mappings) - only if only is not None else set()
    videos, plan["issues"] = archived_videos(root, mappings, ignored)
    if not videos:
        if approval is not None:
            raise ValueError("The archive changed. Preview the update again.")
        plan["issues"].append("No archived videos with usable metadata were found at the current output path.")
        return plan
    series, title = export_identity(subscription, playlist, videos)
    with closing(sqlite3.connect(":memory:")) as preview:
        if db_path.exists():
            with closing(sqlite3.connect(db_path.as_uri() + "?mode=ro", uri=True)) as saved:
                saved.backup(preview)
        prepare_export_database(preview)
        if key:
            catalog, shorts = publication_catalog(preview, subscription, series, playlist, key, videos, refresh=year is not None)
            archived_shorts = {video_id for _, video_id, _, _ in videos if video_id in shorts}
            videos = [video for video in videos if video[1] not in shorts]
            if not videos:
                raise ValueError("The archive contains no eligible videos after excluding YouTube Shorts.")
            if year is None:
                videos = publication_videos(videos, catalog)
                numbers = reserve_publication_numbers(preview, exporter, series, videos, catalog)
            else:
                current = exporter.reserve_numbers(preview, series, [])
                videos, assignments, changes = publication_assignments(exporter, series, year, videos, catalog, current)
                if any(video_id in current and current[video_id][0] in assignments["years"] for video_id in archived_shorts):
                    raise ValueError("This season contains a Short with a saved episode number. Its existing files and number were left in place.")
                assignments["publication_rows"] = [
                    row for row in assignments["publication_rows"]
                    if row[0] not in shorts or row[0] in mappings
                ]
                check_shared_renumbering(archive, root, {video_id for video_id, _, _, _ in assignments["publication_rows"]})
                numbers = {video_id: (season, number, stem) for video_id, season, number, stem in assignments["publication_rows"]}
                visible_count = sum(timestamp.startswith(str(year)) for timestamp, _ in catalog.values())
        else:
            videos = [video for video in videos if not is_archived_short(video[2])]
            if not videos:
                raise ValueError("The archive contains no eligible videos after excluding YouTube Shorts.")
            numbers = exporter.reserve_numbers(preview, series, videos)
        show = media_show_folder(preview, exporter, root, library, series, title, videos, in_place)

    move_plan, journal = plan_media_moves(root, library, archive, show, videos, numbers)
    move_plan["issues"] = plan["issues"] + move_plan["issues"]
    plan = move_plan
    if year is not None:
        plan["renumbering"] = changes
        plan["visible_uploads"] = visible_count
        plan["publication_order"] = bool(key)
        journal["episode_assignments"] = assignments
    signature = hashlib.sha256(path.read_bytes())
    for aired, video_id, metadata, source in videos:
        details = source.stat()
        signature.update(json.dumps(
            [str(source), details.st_size, details.st_mtime_ns, aired.isoformat(), metadata],
            sort_keys=True,
        ).encode())
    for item in plan["files"]:
        details = Path(item["source"]).stat()
        signature.update(json.dumps([details.st_size, details.st_mtime_ns, details.st_ino]).encode())
    signature.update(json.dumps([plan, journal], sort_keys=True).encode())
    if not plan["issues"] and (year is None or plan["renumbering"]):
        plan["approval"] = signature.hexdigest()
    if approval is not None:
        if approval != plan["approval"] or not plan["approval"]:
            raise ValueError("The upload listing, archive, files, or settings changed. Preview the update again.")
        with closing(sqlite3.connect(db_path)) as database:
            prepare_export_database(database)
            media_show_folder(database, exporter, root, library, series, title, videos, in_place)
            if key:
                save_publication_catalog(database, series, catalog, shorts)
            if year is None:
                if key:
                    reserve_publication_numbers(database, exporter, series, videos, catalog)
                else:
                    exporter.reserve_numbers(database, series, videos)
            else:
                exporter.reserve_numbers(database, series, [])
            apply_media_moves(archive, root, library, show, series, title, videos, database, exporter, journal)
    return plan


def youtube_tv_export(path, config_path, state, name_filter, phase, exporter, approval, year=None):
    import sqlite3
    from contextlib import closing
    if phase == "preview" or phase == "apply":
        with redirect_stdout(sys.stderr):
            plan = media_update(Path(path), config_path, state, approval if phase == "apply" else None, exporter, year=year)
        print(json.dumps(plan))
        return
    config = load_config(config_path)
    subscriptions = Subscription.from_file_path(
        config=config, subscription_path=path,
        subscription_matches=[name_filter] if name_filter else None,
    )
    key = os.environ.get("YTDL_WEB_YOUTUBE_API_KEY", "").strip()
    with closing(sqlite3.connect(Path(state) / "episode-numbers.sqlite3")) as database:
        prepare_export_database(database)
        for subscription in subscriptions:
            target = export_target(subscription)
            if target is None:
                continue
            root, library, playlist, archive, in_place = target
            mappings = subscription.download_archive.mapping.entry_mappings
            if move_journal(archive).exists():
                raise ValueError(f"Resume the pending media move for {subscription.name} before downloading.")
            if phase == "before":
                # Existing media belongs to the migration workflow. Keep the baseline
                # across retries so a failed export can pick up new files next time.
                with database:
                    database.execute(
                        "INSERT OR IGNORE INTO export_baseline VALUES (?, ?)",
                        (str(archive), json.dumps(sorted(mappings))),
                    )
                continue
            baseline = database.execute(
                "SELECT ignored_ids FROM export_baseline WHERE archive = ?", (str(archive),)
            ).fetchone()
            if baseline is None:
                raise ValueError(f"No export baseline for {subscription.name!r}")
            ignored = set(json.loads(baseline[0]))
            videos, issues = archived_videos(root, mappings, ignored)
            for issue in issues:
                print(issue)
            if not videos:
                continue
            series, title = export_identity(subscription, playlist, videos)
            if key:
                catalog, shorts = publication_catalog(database, subscription, series, playlist, key, videos)
                videos = [video for video in videos if video[1] not in shorts]
                if not videos:
                    continue
                videos = publication_videos(videos, catalog)
                numbers = reserve_publication_numbers(database, exporter, series, videos, catalog)
            else:
                videos = [video for video in videos if not is_archived_short(video[2])]
                if not videos:
                    continue
                numbers = exporter.reserve_numbers(database, series, videos)
            show = media_show_folder(database, exporter, root, library, series, title, videos, in_place)
            plan, journal = plan_media_moves(root, library, archive, show, videos, numbers)
            if plan["issues"]:
                raise ValueError("\n".join(plan["issues"]))
            apply_media_moves(archive, root, library, show, series, title, videos, database, exporter, journal)
            print(f"YouTube TV library updated for {subscription.name}: {len(videos)} episode(s).")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("path")
    parser.add_argument("config", nargs="?")
    parser.add_argument("--snapshot", action="store_true")
    parser.add_argument("--check-profile", action="store_true")
    parser.add_argument("--add-subscription", action="store_true")
    parser.add_argument("--delete-subscription", action="store_true")
    parser.add_argument("--rename-subscription", action="store_true")
    parser.add_argument("--youtube-tv-export", choices=("before", "after", "preview", "apply"))
    parser.add_argument("--export-state")
    parser.add_argument("--export-name-filter")
    parser.add_argument("--export-approval")
    parser.add_argument("--renumber-year", type=int)
    args = parser.parse_args()
    if args.youtube_tv_export:
        try:
            from types import ModuleType

            exporter = ModuleType("media_exporter")
            exec(sys.stdin.read(), exporter.__dict__)
            youtube_tv_export(
                args.path, args.config, args.export_state, args.export_name_filter,
                args.youtube_tv_export, exporter, args.export_approval, args.renumber_year,
            )
        except Exception as error:
            print(f"YouTube TV export failed: {error}", file=sys.stderr)
            return 3
        return 0
    if args.add_subscription or args.delete_subscription or args.rename_subscription:
        try:
            with redirect_stdout(sys.stderr):
                edit = next(edit for enabled, edit in (
                    (args.add_subscription, append_subscription),
                    (args.delete_subscription, remove_subscription),
                    (args.rename_subscription, rename_subscription),
                ) if enabled)
                result = edit_subscriptions(args.path, args.config, json.load(sys.stdin), edit)
        except Exception as error:
            print(str(error), file=sys.stderr)
            return 3
        print(result)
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
