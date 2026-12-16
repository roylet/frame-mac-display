# Full immersion photos

360° photos for Full immersion's photo looks (`PHOTOS` in `src/immersion.rs`), built into the
program. Equirectangular, 8192×4096 sRGB JPEG: at the surround's 2048 px per 90° face that's
about 23 pixels per degree, a little more than the Frame's panel shows.

| File | Look | Source | Licence |
|---|---|---|---|
| `spiaggia_di_mondello.jpg` | Beach | [Poly Haven: Spiaggia di Mondello](https://polyhaven.com/a/spiaggia_di_mondello) | CC0 |
| `alps_field.jpg` | Alpine meadow | [Poly Haven: Alps Field](https://polyhaven.com/a/alps_field) | CC0 |
| `venice_sunset.jpg` | Venice sunset | [Poly Haven: Venice Sunset](https://polyhaven.com/a/venice_sunset) | CC0 |
| `shanghai_bund.jpg` | Shanghai night | [Poly Haven: Shanghai Bund](https://polyhaven.com/a/shanghai_bund) | CC0 |
| `nasa_starmap_2020.jpg` | Milky Way | [NASA SVS: Deep Star Maps 2020](https://svs.gsfc.nasa.gov/4851) (Hipparcos-2, Tycho-2, Gaia DR2) | NASA media, public domain. Credit: NASA/Goddard Space Flight Center Scientific Visualization Studio |

Poly Haven's photos are their "Tonemapped JPG" (8192×4096), as downloaded, except Alps Field,
whose JPG is quality 100 (54 MB): re-encoded at quality 95. The star map is
`starmap_2020_8k.exr` (linear light), scaled by 1.4, clipped to 0…1 and encoded as sRGB
(quality 95, no chroma subsampling, for the stars' colours), in celestial coordinates.

To add one: put a 2:1 equirectangular JPEG here, add its name to `LOOKS` and a `Photo` to
`PHOTOS` (same order), and list it above.
