Pod::Spec.new do |s|
  s.name             = 'PaseoEt'
  s.version          = '0.1.0'
  s.summary          = 'Eternal Terminal transport for Paseo on iOS'
  s.homepage         = 'https://paseo.sh'
  s.license          = 'Apache-2.0'
  s.author           = 'Paseo'
  s.platforms        = { :ios => '16.0' }
  s.swift_version    = '5.4'
  s.source           = { :path => '.' }
  s.static_framework = true
  s.source_files     = '*.swift'
  s.dependency 'ExpoModulesCore'

  # The iOS ET preview builds this XCFramework before pod installation.
  framework = 'Frameworks/PaseoEtNative.xcframework'
  if File.directory?(File.join(__dir__, framework))
    s.vendored_frameworks = framework
    s.libraries = 'z'
  end
end
