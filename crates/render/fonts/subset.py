"""Build ferrite-icons.ttf: the icons the desktop UI draws, cut out of
Microsoft's Fluent System Icons (MIT, see LICENSE-fluent-icons.txt).

The UI refers to icons by the code points they have in Segoe Fluent Icons /
Segoe MDL2 Assets (`mod icon` in crates/ui/src/*.rs). This script puts the
matching Fluent System glyph at each of those code points, so the UI code is
the same whichever of the fonts draws it.

To add an icon: pick it at https://aka.ms/fluentui-system-icons, add a row
to ICONS, and run

    uv run --with fonttools python subset.py \
        FluentSystemIcons-Regular.ttf FluentSystemIcons-Regular.json ferrite-icons.ttf

with the two input files from the `fonts` folder of
https://github.com/microsoft/fluentui-system-icons.
"""

import json
import sys

from fontTools import subset
from fontTools.ttLib import TTFont
from fontTools.ttLib.tables._c_m_a_p import CmapSubtable

FAMILY = "Ferrite Icons"

# Code point in the UI code -> Fluent System icon. 16 px outlines, as
# docs/DESIGN.md asks; the 12 px cuts are for glyphs drawn below 10 px.
ICONS = {
    0xE701: "rss_16",                   # RSS (toolbar)
    0xE70D: "chevron_down_12",          # sort, descending
    0xE70E: "chevron_up_12",            # sort, ascending
    0xE710: "add_16",                   # Add torrent
    0xE711: "dismiss_16",               # remove a line in a panel
    0xE713: "settings_16",              # Settings
    0xE71B: "link_16",                  # Add magnet; Cross-seeding
    0xE721: "search_16",                # Search
    0xE72B: "arrow_left_16",            # back
    0xE72D: "share_16",                 # BitTorrent
    0xE73E: "checkmark_16",             # Completed; a ticked box
    0xE74A: "arrow_up_16",              # Move to top of queue
    0xE74B: "arrow_down_16",            # Move to bottom of queue
    0xE74D: "delete_16",                # Remove
    0xE768: "play_16",                  # Resume
    0xE769: "pause_16",                 # Pause; Paused
    0xE774: "globe_16",                 # Connection
    0xE783: "error_circle_16",          # Errored
    0xE790: "color_16",                 # Interface
    0xE896: "arrow_download_16",        # Downloading; Downloads
    0xE898: "arrow_upload_16",          # Seeding
    0xE8AB: "arrow_swap_16",            # Proxy
    0xE8B7: "folder_16",                # Browse; Open
    0xE8C8: "copy_16",                  # Copy
    0xE8EC: "tag_16",                   # Labels; a tag
    0xE8F1: "rss_16",                   # RSS (settings)
    0xE8FD: "text_bullet_list_ltr_16",  # All
    0xE945: "flash_16",                 # Active
    0xE946: "info_16",                  # Details
    0xE99A: "bot_16",                   # Agents & automation
    0xEB41: "window_16",                # Web interface
    0xEC4A: "top_speed_16",             # Speed
}


def main(source, codepoints, out):
    names = json.load(open(codepoints))
    font = TTFont(source)
    glyph_of = font.getBestCmap()
    wanted = {cp: glyph_of[names[f"ic_fluent_{icon}_regular"]] for cp, icon in ICONS.items()}

    options = subset.Options()
    options.layout_features = []  # the source maps icon names to glyphs with ligatures
    options.drop_tables += ["GSUB"]
    options.name_IDs = []
    options.notdef_outline = True
    subsetter = subset.Subsetter(options)
    subsetter.populate(glyphs=sorted(set(wanted.values())))
    subsetter.subset(font)

    # The source records a left side bearing of 0 for every glyph, with
    # glyph headers to match. Saving recomputes the headers, and a rasterizer
    # then moves each outline to the bearing: every icon ends up flush left
    # in its box. Record the real bearings so they stay where they were drawn.
    glyf, hmtx = font["glyf"], font["hmtx"]
    for glyph_name in font.getGlyphOrder():
        glyph = glyf[glyph_name]
        glyph.recalcBounds(glyf)
        hmtx[glyph_name] = (hmtx[glyph_name][0], getattr(glyph, "xMin", 0))

    table = CmapSubtable.newSubtable(4)
    table.platformID, table.platEncID, table.language = 3, 1, 0
    table.cmap = wanted
    font["cmap"].tables = [table]

    name = font["name"]
    name.names = []
    for name_id, text in [
        (0, "Copyright (c) Microsoft Corporation. A subset of Fluent System Icons, MIT License."),
        (1, FAMILY),
        (2, "Regular"),
        (4, FAMILY),
        (6, FAMILY.replace(" ", "")),
    ]:
        name.setName(text, name_id, 3, 1, 0x409)
        name.setName(text, name_id, 1, 0, 0)
    font.save(out)


if __name__ == "__main__":
    main(*sys.argv[1:4])
