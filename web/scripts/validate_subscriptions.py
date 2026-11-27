"""Validate with the installed ytdl-sub version and report which stage failed."""

import os
import sys

from ytdl_sub.config.config_file import ConfigFile
from ytdl_sub.subscriptions.subscription import Subscription
from ytdl_sub.utils.yaml import load_yaml


def main():
    path = sys.argv[1]
    config_path = sys.argv[2] if len(sys.argv) > 2 else None

    try:
        load_yaml(path)
    except Exception as error:
        print(str(error), file=sys.stderr)
        return 2

    try:
        if config_path is not None:
            config = ConfigFile.from_file_path(config_path)
        elif os.path.isfile("config.yaml"):
            config = ConfigFile.from_file_path("config.yaml")
        else:
            config = ConfigFile.default()
        Subscription.from_file_path(config=config, subscription_path=path)
    except Exception as error:
        print(str(error), file=sys.stderr)
        return 3

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
