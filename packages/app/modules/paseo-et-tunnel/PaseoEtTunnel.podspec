# The ET tunnel SDK is optional at build time. `scripts/vendor-et-sdk.mjs` copies it
# into ios/vendor/ETTunnel. Without it the module still builds: zstd, secrets, key
# generation and plain TCP work, and etAvailable() returns false.
vendor = File.join(__dir__, 'ios', 'vendor', 'ETTunnel')
has_et = File.exist?(File.join(vendor, 'CETTunnel.xcframework')) &&
  File.exist?(File.join(vendor, 'include', 'module.modulemap'))

has_lan = File.directory?(File.join(__dir__, 'ios/vendor/PaseoLan.xcframework'))

Pod::Spec.new do |s|
  s.name           = 'PaseoEtTunnel'
  s.version        = '0.1.0'
  s.summary        = 'Eternal Terminal tunnels, SSH bootstrap and zstd for Paseo'
  s.description    = 'Opens ET tunnels to a Paseo daemon, runs SSH commands with pinned host keys, and decodes zstd frames'
  s.license        = 'Apache-2.0'
  s.author         = 'Paseo'
  s.homepage       = 'https://paseo.sh'
  s.platforms      = { :ios => '16.4' }
  s.swift_version  = '5.9'
  s.source         = { :path => '.' }
  s.static_framework = true

  s.dependency 'ExpoModulesCore'

  # Keep zstd's internal headers out of the target's header map; the .c files
  # include them by relative path.
  s.preserve_paths = 'cpp/zstd/**/*'
  sources = [
    'ios/*.swift',
    'cpp/paseo_zstd.{c,h}',
    'cpp/zstd/common/*.c',
    'cpp/zstd/decompress/*.c',
  ]
  public_headers = ['cpp/paseo_zstd.h']
  swift_conditions = '$(inherited)'
  xcconfig = {
    'DEFINES_MODULE' => 'YES',
    'SWIFT_COMPILATION_MODE' => 'wholemodule',
    'GCC_PREPROCESSOR_DEFINITIONS' => '$(inherited) ZSTD_DISABLE_ASM=1 ZSTD_LEGACY_SUPPORT=0',
  }

  frameworks = []
  if has_et
    sources += [
      'ios/vendor/ETTunnel/Sources/*.swift',
      'ios/et/paseo_ssh_exec.{c,h}',
    ]
    public_headers += ['ios/et/paseo_ssh_exec.h']
    frameworks << 'ios/vendor/ETTunnel/CETTunnel.xcframework'
    s.resource_bundles = { 'PaseoEtTunnelNotices' => ['ios/vendor/ETTunnel/mobile-third-party.zip'] }
    swift_conditions = '$(inherited) PASEO_ET_TUNNEL'
    # The SDK sources `import CETTunnel`. CocoaPods copies the xcframework slice, with its
    # Headers/module.modulemap, to this dir and already puts it on HEADER_SEARCH_PATHS. Point
    # Swift at that same dir: a second copy of the module map elsewhere on the search path
    # makes clang fail with "redefinition of module 'CETTunnel'".
    xcconfig['SWIFT_INCLUDE_PATHS'] = '$(inherited) "${PODS_XCFRAMEWORKS_BUILD_DIR}/PaseoEtTunnel/Headers"'
  end

  if has_lan
    sources << 'cpp/paseo_lan.h'
    public_headers << 'cpp/paseo_lan.h'
    frameworks << 'ios/vendor/PaseoLan.xcframework'
    swift_conditions += ' PASEO_LAN'
  end
  s.vendored_frameworks = frameworks unless frameworks.empty?
  xcconfig['SWIFT_ACTIVE_COMPILATION_CONDITIONS'] = swift_conditions
  s.pod_target_xcconfig = xcconfig
  s.source_files = sources
  s.public_header_files = public_headers
end
