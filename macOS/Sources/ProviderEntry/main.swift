import DriveProvider
import Foundation

// The app-extension loader calls NSExtensionMain. Keep the ObjC principal
// class linked even with release-mode dead stripping enabled.
@_cdecl("DriveFileProviderPrincipalClass")
public func driveProviderPrincipalClass() -> AnyClass { DriveFileProvider.self }
