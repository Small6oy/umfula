# Project page

The page at https://small6oy.github.io/umfula/, published by `.github/workflows/pages.yml` on every push to `main` that touches `site/`.

- `index.html` is the whole page: HTML, CSS and script in one file, no build step, no tracking. Fonts come from Google Fonts.
- The hero map is drawn on a canvas with example cameras and clients (no real addresses). It animates only while it is on screen and stays still with reduced motion.
- Version and download links are filled from the latest GitHub release when the page loads; the version written in the file is the fallback.

Preview locally:

```sh
python3 -m http.server 4173 --directory site
```

Then open http://localhost:4173/.
