import path from "node:path";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

export default defineConfig({
    base: process.env.VITE_PUBLIC_BASE || "/",
    plugins: [react()],
    resolve: {
        alias: {
            "@api": path.resolve(import.meta.dirname, "./src/api"),
            "@assets": path.resolve(import.meta.dirname, "./src/assets"),
            "@components": path.resolve(import.meta.dirname, "./src/components"),
            "@context": path.resolve(import.meta.dirname, "./src/context"),
            "@domains": path.resolve(import.meta.dirname, "./src/domains"),
            "@hooks": path.resolve(import.meta.dirname, "./src/hooks"),
            "@router": path.resolve(import.meta.dirname, "./src/router"),
            "@pages": path.resolve(import.meta.dirname, "./src/pages"),
            "@layouts": path.resolve(import.meta.dirname, "./src/layouts"),
            "@sections": path.resolve(import.meta.dirname, "./src/sections"),
            "@services": path.resolve(import.meta.dirname, "./src/services"),
            "@utils": path.resolve(import.meta.dirname, "./src/utils"),
            "@data": path.resolve(import.meta.dirname, "./src/data"),
            "@store": path.resolve(import.meta.dirname, "./src/store"),
        },
    },
});
