### Range control

| Control | Type   | Units |
|---------|--------|-------|
| range   | number | m     |

The range of a radar describes the maximum distance from the radar antenna that the beam is picking up targets from. At API level it is always in meters.

Some radars support both metric and nautical miles, in which case there is also a control `rangeUnits`. Once a type of unit has been selected, the server sticks to that type of unit when choosing a new range.

To change range, set `range` to one of the `validValues` of the `range` control in the radar's capabilities. These are the ranges in the selected unit, and they change with `rangeUnits`. To zoom in or out, pick the next lower or higher one. Don't step through `supportedRanges` for this: it lists the ranges of all units together, so the next entry can be one that the server turns back into the current range.

The API allows you to ask for _any_ distance in meters; the server then sets the nearest range the radar has in the selected unit. For instance, with metric units and ranges of 3000 m and 4000 m, asking for 3400 gives 3000 m and asking for 3600 gives 4000 m. Read the control back to see which range was chosen.

