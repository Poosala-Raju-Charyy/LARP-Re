# Low-VRAM preset (GPUs with 8 GB of video memory or less)

On Series X, the title defaults to 4K. That can exceed the available video memory on cards with 8 GB or less and cause very low frame rates. The startup advisor reports this only when Series X is selected and no supported resolution has been explicitly chosen. It skips the DXGI adapter probe for Series S and after a valid resolution has been saved or supplied through an environment variable.

Set `LARP_NO_ADVISOR=1` to hide the advisor. A saved resolution is read from the current title's `data/<title>/settings.ini`; another title's settings do not affect the check.

## Recommended settings for the 8 GB tier

The current settings recommender proposes Series S and 1080p output for this tier. On an 8 GB card it also proposes balanced upscaling and one level lower texture detail; on 6 GB or less it proposes two levels lower texture detail. Choose Series S in the F10 console selector, then set the title's picture settings:

```ini
[picture]
resolution = 1920x1080
upscaler = dlss            ; use fsr on a supported non-NVIDIA GPU
upscaler_mode = balanced
texture_detail = 1 level down
```

The recommender leaves frame generation at its default for this tier and keeps `stream_budget` at its default. If VRAM pressure remains, try `texture_detail = 2 levels down` before changing streaming budgets; a stream budget below the title's needs can starve streaming.

The advisor stops warning after a supported resolution is explicitly selected, including when the F10 menu saves the 1080p recommendation. It does not require the user to restart with Series S if they have already selected a supported resolution.
