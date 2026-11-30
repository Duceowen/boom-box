# Content guidelines

Boom-Box ships color themes, short translations, and tiny corner animations. None of those may put a person at risk with their government, or make fun of anyone. This file is the rule for future themes, translations, and drawings.

## Do not add

- Flags, coats of arms, seals, or layouts that read as one (stripes, crosses, stars arranged as a banner).
- Maps, borders, or disputed places. Do not draw a country, and do not name a contested region.
- Political parties, leaders, slogans, or protests.
- Military, historical-war, or national-security imagery. Nothing from the 1930s–40s in Germany or Austria, and no banned symbols anywhere.
- Religious symbols.
- Ethnic stereotypes, caricatures of people, or jokes about an accent, a body, or a culture.
- For Chinese locales and the China palette specifically: no maps, no mention of Taiwan, Tibet, or other political topics, no puns on public figures, and no characters borrowed from other companies' stories.

A palette may use a place name ("Finland", "中国") as the name of a color theme. The name is only a name. The picture is not a flag.

## Do add

Neutral, friendly things: food, animals, plants, weather, music, sport. Draw them as simple geometry. Do not copy anyone else's artwork.

The corner animation is defined in the theme file (a few shapes, a motion, a caption key). New ones go through this list before they are merged.

## Translations

- UI copy stays on audio: channels, volume, the microphone, themes, and the language picker.
- Do not translate a locale by assigning someone a political identity. A Traditional Chinese system tag is not rewritten to Simplified Chinese. A generic French tag is not rewritten to Swiss French. See `resolve_system` in `crates/boombox-app/src/i18n.rs`.
- Every non-English file is a machine draft until a native speaker reviews it. The file's `_meta.review` line says so. Do not delete that line until the review happens.
- Irish and Scottish Gaelic are not shipped yet. Add them as their own files when a speaker can review them. Do not machine-fill them and call them done.

## What shipped first

Reviewed against this list: the twelve themes (Original, England, Scotland, Ireland, Spain, Mexico, Argentina, Finland, Germany, Austria, China, Switzerland) and their corner animations (a light, a robin, a red squirrel, a wren, an orange, an axolotl, a cup of leaves, cloudberries, a pretzel, a slice of cake, a cup of tea, a square of chocolate). They are colors and small drawings of food, animals, or plants. None of them is a flag, a map, a cross, a star, or a person.
