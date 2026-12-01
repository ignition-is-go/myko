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
        Thumbnail(photo: photo, contentMode: .fit)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .padding(16)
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
