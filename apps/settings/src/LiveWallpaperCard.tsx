import { Card, Row, Segmented, Select, Slider, Toggle } from "./controls";
import {
  type LiveWallpaperConfig,
  type LiveWallpaperDisplays,
  type LiveWallpaperMode,
  type ShaderPreset,
  pickLiveWallpaperVideo,
} from "./config";

export const DEFAULT_LIVE_WALLPAPER: LiveWallpaperConfig = {
  mode: "off",
  videoPath: null,
  shaderPreset: "aurora",
  shaderSpeed: 100,
  audioReactive: true,
  syncMusicAccent: true,
  fpsCap: 30,
  mute: true,
  volume: 50,
  pauseOnFullscreen: true,
  pauseOnMaximized: true,
  pauseOnBattery: true,
  displays: "all",
};

function basename(path: string): string {
  const parts = path.split(/[\\/]/);
  return parts[parts.length - 1] || path;
}

export function LiveWallpaperCard({
  value,
  onChange,
}: {
  value: LiveWallpaperConfig | undefined;
  onChange: (next: LiveWallpaperConfig) => void;
}) {
  const cfg: LiveWallpaperConfig = { ...DEFAULT_LIVE_WALLPAPER, ...value };
  const patch = (partial: Partial<LiveWallpaperConfig>) => onChange({ ...cfg, ...partial });

  const chooseVideo = async () => {
    const picked = await pickLiveWallpaperVideo(cfg.videoPath, "Video files");
    if (picked) {
      patch({ mode: "video", videoPath: picked });
    }
  };

  return (
    <Card title="Live Wallpaper">
      <Row
        label="Mode"
        hint="Runs natively behind desktop icons on D3D11 + Media Foundation with per-display auto-pause."
      >
        <Segmented<LiveWallpaperMode>
          label="Live Wallpaper mode"
          value={cfg.mode}
          options={[
            { value: "off", label: "Off" },
            { value: "shader", label: "Shader" },
            { value: "video", label: "Video" },
          ]}
          onChange={(mode) => patch({ mode })}
        />
      </Row>

      {cfg.mode === "shader" ? (
        <>
          <Row label="Shader preset">
            <Select<ShaderPreset>
              label="Shader preset"
              value={cfg.shaderPreset}
              options={[
                { value: "aurora", label: "Aurora" },
                { value: "mesh-gradient", label: "Mesh Gradient" },
                { value: "audio-waves", label: "Audio Waves" },
                { value: "starfield", label: "Starfield & Comets" },
                { value: "sakura-night", label: "Sakura Night" },
                { value: "liquid-glass", label: "Liquid Glass" },
                { value: "cyber-grid", label: "Cyber Grid" },
                { value: "rain-glass", label: "Night Rain" },
                { value: "snowfall", label: "Snowfall" },
              ]}
              onChange={(shaderPreset) => patch({ shaderPreset })}
            />
          </Row>
          <Row label="Animation speed">
            <Slider
              label="Animation speed"
              value={cfg.shaderSpeed}
              min={25}
              max={200}
              unit="%"
              onChange={(shaderSpeed) => patch({ shaderSpeed })}
            />
          </Row>
          <Row label="React to audio" hint="Pulses softly with live WASAPI output level.">
            <Toggle
              label="React to audio"
              checked={cfg.audioReactive}
              onChange={(audioReactive) => patch({ audioReactive })}
            />
          </Row>
          <Row label="Sync music accent" hint="Tints the shader using the active track's album art color.">
            <Toggle
              label="Sync music accent"
              checked={cfg.syncMusicAccent}
              onChange={(syncMusicAccent) => patch({ syncMusicAccent })}
            />
          </Row>
        </>
      ) : null}

      {cfg.mode === "video" ? (
        <>
          <Row
            label="Video file"
            hint={cfg.videoPath ? cfg.videoPath : "Choose a local .mp4, .mkv, .mov, or .webm file."}
          >
            <div style={{ display: "flex", gap: 8, alignItems: "center" }}>
              {cfg.videoPath ? (
                <span style={{ fontSize: 12, opacity: 0.78 }}>{basename(cfg.videoPath)}</span>
              ) : null}
              <button type="button" className="button" onClick={chooseVideo}>
                {cfg.videoPath ? "Change…" : "Choose video…"}
              </button>
            </div>
          </Row>
          <Row label="Mute video audio">
            <Toggle
              label="Mute video audio"
              checked={cfg.mute}
              onChange={(mute) => patch({ mute })}
            />
          </Row>
          {!cfg.mute ? (
            <Row label="Volume">
              <Slider
                label="Volume"
                value={cfg.volume}
                min={0}
                max={100}
                unit="%"
                onChange={(volume) => patch({ volume })}
              />
            </Row>
          ) : null}
        </>
      ) : null}

      {cfg.mode !== "off" ? (
        <>
          <Row label="Displays" hint="Each display pauses independently when covered.">
            <Segmented<LiveWallpaperDisplays>
              label="Displays"
              value={cfg.displays}
              options={[
                { value: "all", label: "All displays" },
                { value: "primary", label: "Primary only" },
              ]}
              onChange={(displays) => patch({ displays })}
            />
          </Row>
          <Row label="Frame rate cap">
            <Segmented<"30" | "60">
              label="Frame rate cap"
              value={cfg.fpsCap <= 30 ? "30" : "60"}
              options={[
                { value: "30", label: "30 FPS" },
                { value: "60", label: "60 FPS" },
              ]}
              onChange={(fpsCap) => patch({ fpsCap: Number(fpsCap) })}
            />
          </Row>
          <Row label="Pause on fullscreen" hint="Pauses that display when a fullscreen game or video runs.">
            <Toggle
              label="Pause on fullscreen"
              checked={cfg.pauseOnFullscreen}
              onChange={(pauseOnFullscreen) => patch({ pauseOnFullscreen })}
            />
          </Row>
          <Row label="Pause on maximized" hint="Pauses that display when a maximized window covers it.">
            <Toggle
              label="Pause on maximized"
              checked={cfg.pauseOnMaximized}
              onChange={(pauseOnMaximized) => patch({ pauseOnMaximized })}
            />
          </Row>
          <Row label="Pause on battery" hint="Saves power on laptops and Battery Saver mode.">
            <Toggle
              label="Pause on battery"
              checked={cfg.pauseOnBattery}
              onChange={(pauseOnBattery) => patch({ pauseOnBattery })}
            />
          </Row>
        </>
      ) : null}
    </Card>
  );
}
