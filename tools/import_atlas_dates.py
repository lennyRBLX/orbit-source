#!/usr/bin/env python3
"""Refresh Orbit's offline release dates from Atlas's PS4 and PS5 feeds."""

from collections import defaultdict
from datetime import date
import json
from pathlib import Path
import re
from tempfile import TemporaryDirectory
from urllib.request import urlopen


OUTPUT = Path(__file__).resolve().parents[1] / 'catalog/atlas-release-dates.json'
BASE = 'https://raw.githubusercontent.com/JigSawFr/Atlas/data/platforms'


def title_dates(feed, platform):
    if feed.get('schema') != 1 or feed.get('platform') != platform:
        raise ValueError(f'Unexpected Atlas {platform} feed')
    prefix = 'CUSA' if platform == 'ps4' else 'PPSA'
    product = re.compile(rf'(?:[A-Z]{{2}}[0-9]{{4}}-)?({prefix}[0-9]{{5}})(?:_[0-9]{{2}}-[A-Z0-9]+)?')
    candidates = defaultdict(set)
    for game in feed['games'].values():
        raw = str(game.get('release', ''))
        if not re.fullmatch(r'[0-9]{8}', raw):
            continue
        try:
            day = date(int(raw[:4]), int(raw[4:6]), int(raw[6:])).isoformat()
        except ValueError:
            continue
        for identifier in game.get('ps_product', []):
            match = product.fullmatch(identifier)
            if match:
                candidates[match[1]].add(day)
    # A product claimed by multiple games with conflicting dates is ambiguous.
    return {tid: next(iter(days)) for tid, days in candidates.items() if len(days) == 1}


def main():
    dates = {}
    for platform in ('ps4', 'ps5'):
        with urlopen(f'{BASE}/{platform}/games.json', timeout=30) as response:
            feed = json.load(response)
        found = title_dates(feed, platform)
        if not found:
            raise ValueError(f'Atlas returned no usable {platform} release dates')
        print(f'{platform}: {len(found)} title IDs, Atlas snapshot {feed["generated"]}')
        dates.update(found)
    # Keep the previous offline copy if fetching either platform fails.
    with TemporaryDirectory(dir=OUTPUT.parent) as directory:
        snapshot = Path(directory) / OUTPUT.name
        snapshot.write_text(json.dumps(dates, sort_keys=True, indent=2) + '\n')
        snapshot.replace(OUTPUT)


if __name__ == '__main__':
    main()
