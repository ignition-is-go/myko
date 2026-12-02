import ImageIO
import SwiftUI

/// One photo, large, with its caption and what this device holds of it.
struct PhotoScreen: View {
    @EnvironmentObject private var store: PhotoStore
    let photoID: String
    @State private var caption = ""

    var body: some View {
        if let photo = store.photo(photoID) {
            GeometryReader { space in
                if space.size.width >= 680 {
                    HStack(spacing: 0) {
                        picture(photo)
                        Divider()
                        info(photo).frame(width: 300)
                    }
                } else {
                    VStack(spacing: 0) {
                        picture(photo).frame(height: min(space.size.height * 0.55, space.size.width))
                        info(photo)
                    }
                }
            }
            .navigationTitle(photo.caption)
            .onAppear { caption = photo.caption }
        } else {
            ContentUnavailableView("Not on this \(Platform.deviceWord)", systemImage: "photo")
        }
    }

    private func picture(_ photo: PhotoView) -> some View {
        FullSizePicture(photo: photo)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(.background.secondary)
    }

    private func info(_ photo: PhotoView) -> some View {
        Form {
            Section("Caption") {
                TextField("Caption", text: $caption)
                    .onSubmit(save)
                    .accessibilityIdentifier("caption-field")
                Button("Save Caption", action: save)
                    .disabled(caption == photo.caption)
                    .accessibilityIdentifier("save-caption")
            }
            Section("Info") {
                LabeledContent("Size", value: "\(photo.width) × \(photo.height)")
                if photo.arriving {
                    LabeledContent("On this \(Platform.deviceWord)") {
                        ProgressView(value: photo.progress).frame(maxWidth: 120)
                    }
                } else {
                    LabeledContent("On this \(Platform.deviceWord)", value: "Complete")
                }
            }
        }
        .formStyle(.grouped)
    }

    private func save() {
        store.run(["caption \(photoID) \(caption)"])
    }
}

/// What the detail view can show of a photo's original on this device.
private enum FullSize {
    /// The original is complete here and being decoded; the thumbnail stands in.
    case decoding
    case shown(CGImage)
    /// Some of the original has not arrived; the thumbnail stands in.
    case arriving
    /// The bytes are here but do not decode as an image.
    case unreadable
}

/// The photo's original, decoded off the main thread at the size it is drawn, with pinch to zoom.
private struct FullSizePicture: View {
    @EnvironmentObject private var store: PhotoStore
    @Environment(\.displayScale) private var displayScale
    let photo: PhotoView
    @State private var fullSize = FullSize.decoding
    @State private var zoom: CGFloat = 1
    @GestureState private var pinch: CGFloat = 1

    var body: some View {
        GeometryReader { space in
            ZStack(alignment: .bottom) {
                picture
                    .scaleEffect(zoom * pinch)
                    .frame(width: space.size.width, height: space.size.height)
                    .clipped()
                    .gesture(zooming)
                    .onTapGesture(count: 2) { withAnimation { zoom = 1 } }
                caption
            }
            .task(id: DecodeRequest(photo: photo.id, held: photo.originalHeld, pixels: pixels(space.size))) {
                await decode(longestSide: pixels(space.size))
            }
        }
        .padding(16)
    }

    @ViewBuilder private var picture: some View {
        if case .shown(let image) = fullSize {
            Image(image, scale: displayScale, label: Text(photo.caption))
                .resizable()
                .interpolation(.high)
                .aspectRatio(contentMode: .fit)
                .accessibilityIdentifier("photo-full-size")
        } else {
            Thumbnail(photo: photo, contentMode: .fit)
        }
    }

    @ViewBuilder private var caption: some View {
        switch fullSize {
        case .arriving:
            VStack(spacing: 6) {
                Text("Full size is still arriving on this \(Platform.deviceWord)")
                ProgressView(value: photo.progress).frame(maxWidth: 200)
            }
            .notice()
            .accessibilityIdentifier("photo-arriving")
        case .unreadable:
            Text("The original on this \(Platform.deviceWord) does not open as an image").notice()
        case .decoding:
            ProgressView().notice()
        case .shown:
            EmptyView()
        }
    }

    private var zooming: some Gesture {
        MagnifyGesture()
            .updating($pinch) { value, pinch, _ in pinch = value.magnification }
            .onEnded { value in zoom = min(max(zoom * value.magnification, 1), 8) }
    }

    private func pixels(_ size: CGSize) -> Int {
        Int((max(size.width, size.height) * displayScale).rounded(.up))
    }

    private func decode(longestSide: Int) async {
        guard !photo.arriving else {
            fullSize = .arriving
            // Asking starts the fetch when nothing is fetching the original yet.
            _ = await store.original(photo.id)
            return
        }
        if case .shown = fullSize {} else { fullSize = .decoding }
        guard let bytes = await store.original(photo.id) else {
            fullSize = .arriving
            return
        }
        let image = await Task.detached(priority: .userInitiated) {
            downsample(bytes, longestSide: longestSide)
        }.value
        guard !Task.isCancelled else { return }
        fullSize = image.map(FullSize.shown) ?? .unreadable
    }
}

/// What the decode depends on: more of the original or a new drawn size decodes again.
private struct DecodeRequest: Equatable {
    let photo: String
    let held: UInt64
    let pixels: Int
}

/// Decodes `bytes` no larger than `longestSide` pixels, turned upright, without decoding the full original.
private func downsample(_ bytes: Data, longestSide: Int) -> CGImage? {
    guard longestSide > 0,
          let source = CGImageSourceCreateWithData(bytes as CFData, [kCGImageSourceShouldCache: false] as CFDictionary)
    else { return nil }
    let options: [CFString: Any] = [
        kCGImageSourceCreateThumbnailFromImageAlways: true,
        kCGImageSourceCreateThumbnailWithTransform: true,
        kCGImageSourceShouldCacheImmediately: true,
        kCGImageSourceThumbnailMaxPixelSize: longestSide,
    ]
    return CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary)
}

private extension View {
    func notice() -> some View {
        padding(.horizontal, 12)
            .padding(.vertical, 8)
            .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 10))
            .padding(12)
    }
}
