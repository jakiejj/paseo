const { getDefaultConfig } = require("expo/metro-config");
const { resolve } = require("metro-resolver");
const path = require("path");

const projectRoot = __dirname;
const appNodeModulesRoot = path.resolve(projectRoot, "node_modules");
const appSrcRoot = path.resolve(projectRoot, "src");
const isWatchdogBuild = process.env.PASEO_WATCHDOG_BUILD === "1";
const isFdroidBuild = process.env.PASEO_FDROID_BUILD === "1";
const fdroidModuleOverrides = {
  "expo-camera": path.resolve(appSrcRoot, "fdroid/expo-camera.tsx"),
  "expo-notifications": path.resolve(appSrcRoot, "fdroid/expo-notifications.ts"),
};
const customWebPlatform = (process.env.PASEO_WEB_PLATFORM ?? "")
  .trim()
  .replace(/^\./, "")
  .toLowerCase();

const config = getDefaultConfig(projectRoot);
config.cacheVersion = isWatchdogBuild ? "watchdog" : "standard";
const defaultResolveRequest = config.resolver.resolveRequest ?? resolve;

// Keep app exports deterministic across dev machines and CI. Metro's Watchman
// crawler behavior depends on the host Watchman build/capabilities, while the
// node crawler is the path used when Watchman is absent.
config.resolver.useWatchman = false;

const escapedAppSrcRoot = appSrcRoot
  .split(path.sep)
  .map((segment) => segment.replace(/[|\\{}()[\]^$+*?.]/g, "\\$&"))
  .join("[\\\\/]");
const pathSeparatorPattern = "[\\\\/]";

config.resolver.extraNodeModules = {
  ...config.resolver.extraNodeModules,
  react: path.join(appNodeModulesRoot, "react"),
  "react-dom": path.join(appNodeModulesRoot, "react-dom"),
  "react/jsx-runtime": path.join(appNodeModulesRoot, "react/jsx-runtime"),
  "react/jsx-dev-runtime": path.join(appNodeModulesRoot, "react/jsx-dev-runtime"),
};
config.resolver.blockList = new RegExp(
  `(^${escapedAppSrcRoot}${pathSeparatorPattern}.*\\.(test|spec)\\.(ts|tsx)$|${pathSeparatorPattern}__tests__${pathSeparatorPattern}.*)$`,
);

function isLocalModuleImport(moduleName) {
  return (
    moduleName.startsWith("./") ||
    moduleName.startsWith("../") ||
    moduleName.startsWith("@/") ||
    path.isAbsolute(moduleName)
  );
}

function resolveWithCustomWebOverlay(context, moduleName, platform) {
  const shouldResolveCustomWebVariant =
    platform === "web" &&
    customWebPlatform.length > 0 &&
    customWebPlatform !== "web" &&
    isLocalModuleImport(moduleName);

  if (shouldResolveCustomWebVariant) {
    const overlayContext = {
      ...context,
      // Resolve only "<custom-platform>.<ext>" variants in overlay mode.
      sourceExts: context.sourceExts.map((ext) => `${customWebPlatform}.${ext}`),
      preferNativePlatform: false,
    };

    try {
      return defaultResolveRequest(overlayContext, moduleName, null);
    } catch {
      // Ignore overlay misses and continue with normal web resolution.
    }
  }

  return defaultResolveRequest(context, moduleName, platform);
}

// Opt-in: PASEO_RS_ADAPTER=1, or the `rust` app variant, swaps @getpaseo/client for the Rust
// daemon adapter (rust/app-adapter). Unset, the TypeScript daemon client stays.
const rustAdapterDir =
  process.env.PASEO_RS_ADAPTER === "1" || process.env.APP_VARIANT === "rust"
    ? path.resolve(
        process.env.PASEO_RS_ADAPTER_DIR ?? path.resolve(projectRoot, "../../rust/app-adapter"),
      )
    : null;
const rustAdapterSubpaths = {
  "": "src/index.ts",
  "/internal/daemon-client": "src/daemon-client.ts",
  "/internal/daemon-client-transport-types": "src/transport-types.ts",
  "/internal/daemon-client-websocket-transport": "src/websocket-transport.ts",
  "/internal/hosts": "src/hosts.ts",
};
if (rustAdapterDir) {
  config.watchFolders = [...(config.watchFolders ?? []), rustAdapterDir];
}

// Rust builds resolve "<name>.rust.<ext>" before "<name>.<ext>" for local imports, the way
// Electron resolves ".electron.*": app code that reads the Rust daemon through the subscription
// store (src/subscriptions) lives in those files, and the TypeScript daemon's build never sees it.
function resolveWithRustOverlay(context, moduleName, platform) {
  if (rustAdapterDir && isLocalModuleImport(moduleName)) {
    try {
      return defaultResolveRequest(
        {
          ...context,
          sourceExts: context.sourceExts.map((ext) => `rust.${ext}`),
          preferNativePlatform: false,
        },
        moduleName,
        null,
      );
    } catch {
      // No Rust variant; resolve the module as usual.
    }
  }
  return resolveWithCustomWebOverlay(context, moduleName, platform);
}

config.resolver.resolveRequest = (context, moduleName, platform) => {
  if (rustAdapterDir && moduleName.startsWith("@getpaseo/client")) {
    const file = rustAdapterSubpaths[moduleName.slice("@getpaseo/client".length)];
    if (file) {
      return { type: "sourceFile", filePath: path.join(rustAdapterDir, file) };
    }
  }
  if (
    isWatchdogBuild &&
    platform === "android" &&
    /[/\\]Renderer[/\\]shims[/\\]/.test(context.originModulePath) &&
    /implementations\/(ReactFabric|ReactNativeRenderer)-prod$/.test(moduleName)
  ) {
    return defaultResolveRequest(context, moduleName.replace(/-prod$/, "-profiling"), platform);
  }
  if (isFdroidBuild && platform === "android" && fdroidModuleOverrides[moduleName]) {
    return resolveWithCustomWebOverlay(context, fdroidModuleOverrides[moduleName], platform);
  }

  return resolveWithRustOverlay(context, moduleName, platform);
};

// The Rust web build (Paseo RS desktop) evaluates a module when it is first used, not when the
// bundle loads. Screens the user never opens (terminal, editor grammars, KaTeX, most icons) then
// cost their source text only: measured 7.5 MB less JS heap after startup. Only modules imported
// for their side effects (`import "./x"`) still run in import order, so keep registration that
// other modules depend on in such an import. The TypeScript web build and native builds are
// unchanged until someone verifies them with this on.
if (rustAdapterDir) {
  const getTransformOptions = config.transformer.getTransformOptions;
  config.transformer.getTransformOptions = async (entryPoints, options, getDependenciesOf) => {
    const base = (await getTransformOptions?.(entryPoints, options, getDependenciesOf)) ?? {};
    if (options.platform !== "web") return base;
    return { ...base, transform: { ...base.transform, inlineRequires: true } };
  };
}

if (process.env.PASEO_SERVE_SIM_PREVIEW === "1") {
  const { simMiddleware } = require("serve-sim/middleware");
  const originalEnhanceMiddleware = config.server?.enhanceMiddleware;
  config.server = config.server ?? {};
  config.server.enhanceMiddleware = (metroMiddleware, server) => {
    const middleware = originalEnhanceMiddleware
      ? originalEnhanceMiddleware(metroMiddleware, server)
      : metroMiddleware;
    const serveSimulator = simMiddleware({
      basePath: "/.sim",
      device: process.env.PASEO_SERVE_SIM_DEVICE_UDID,
    });
    return (req, res, next) => {
      serveSimulator(req, res, (error) => {
        if (error) {
          if (next) {
            next(error);
            return;
          }
          throw error;
        }
        middleware(req, res, next);
      });
    };
  };
}

module.exports = config;
