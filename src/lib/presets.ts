// The exclusion presets of ch.7, shown with their patterns in the edit
// screen. Mirrors `scanner::patterns::preset_patterns` (core); keep in step.

import type { PresetToggles } from "./api";

export const PRESETS: {
  key: keyof PresetToggles;
  label: "preset.java_script" | "preset.python" | "preset.rust_java" | "preset.other";
  patterns: string[];
}[] = [
  { key: "javascript", label: "preset.java_script", patterns: ["node_modules/", ".next/", ".nuxt/", "dist/"] },
  { key: "python", label: "preset.python", patterns: [".venv/", "venv/", "__pycache__/", "*.pyc"] },
  { key: "rust_java", label: "preset.rust_java", patterns: ["target/", "build/", ".gradle/"] },
  { key: "other", label: "preset.other", patterns: [".DS_Store", "Thumbs.db", "*.log", ".cache/"] },
];
