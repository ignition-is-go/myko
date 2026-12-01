import SwiftUI

/// The first run: whose this device is, by one of their devices nearby, or a fresh start. Its steps replace each
/// other on this one screen.
struct WelcomeScreen: View {
    @EnvironmentObject private var store: PhotoStore
    @State private var startingFresh = false

    private var device: String { Platform.deviceWord }

    var body: some View {
        ScrollView {
            VStack(spacing: 24) {
                VStack(spacing: 8) {
                    Image(systemName: Platform.deviceSymbol)
                        .font(.system(size: 48, weight: .light))
                        .foregroundStyle(.tint)
                    Text("Whose \(device) is this?")
                        .font(.largeTitle.bold())
                        .multilineTextAlignment(.center)
                        .accessibilityIdentifier("node-banner")
                }
                .padding(.top, 32)
                ForEach(store.snapshot?.vouchedForMe ?? [], id: \.peer) { IncomingWord(word: $0) }
                step
            }
            .frame(maxWidth: 480)
            .padding(.horizontal, 20)
            .padding(.bottom, 32)
            .frame(maxWidth: .infinity)
        }
        .background(.background)
        .overlay(alignment: .topTrailing) {
            Button("Not Now") { store.welcome = .closed }
                .padding()
                .accessibilityIdentifier("welcome-later")
        }
    }

    @ViewBuilder
    private var step: some View {
        switch store.snapshot?.joining {
        case .considering(let node)?:
            PickedPrompt(node: node)
        case .waiting(let on)?:
            VStack(spacing: 12) {
                ProgressView()
                Text(on.waitingText)
                    .multilineTextAlignment(.center)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("join-state")
            }
            .padding(.vertical)
        case .notAsked?, .joined?, nil:
            if startingFresh {
                StartFresh(cancel: { startingFresh = false })
            } else {
                choices
            }
        }
    }

    private var choices: some View {
        VStack(spacing: 12) {
            let offers = store.snapshot?.joinOffers ?? []
            Text(offers.isEmpty ? "No device of yours is nearby. Open Myko Photos on one on this network."
                                : "Choose one of your devices nearby, or start fresh.")
                .multilineTextAlignment(.center)
                .foregroundStyle(.secondary)
                .accessibilityIdentifier(offers.isEmpty ? "join-none" : "join-hint")
            ForEach(offers, id: \.peer) { offer in
                Button { store.pick(offer) } label: {
                    BigRow(symbol: offer.symbol, title: offer.name, subtitle: offer.subtitle)
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("me-join-\(offer.name)")
            }
            Button { startingFresh = true } label: {
                BigRow(symbol: "person.crop.circle.badge.plus", title: "I'm new here",
                       subtitle: "Start fresh on this \(device). You can add your other devices afterwards.")
            }
            .buttonStyle(.plain)
            .accessibilityIdentifier("me-new")
        }
    }
}

/// A large tappable row on the welcome screen.
private struct BigRow: View {
    let symbol: String
    let title: String
    let subtitle: String

    var body: some View {
        HStack(spacing: 16) {
            Image(systemName: symbol)
                .font(.title)
                .foregroundStyle(.tint)
                .frame(width: 44)
            VStack(alignment: .leading, spacing: 2) {
                Text(title).font(.headline)
                if !subtitle.isEmpty {
                    Text(subtitle).font(.subheadline).foregroundStyle(.secondary)
                }
            }
            Spacer(minLength: 0)
            Image(systemName: "chevron.right").foregroundStyle(.tertiary)
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.fill.quaternary, in: RoundedRectangle(cornerRadius: 14))
        .contentShape(RoundedRectangle(cornerRadius: 14))
    }
}

/// "I'm new here": the person's name, then a fresh start.
private struct StartFresh: View {
    @EnvironmentObject private var store: PhotoStore
    let cancel: () -> Void
    @State private var name = ""
    @FocusState private var focused: Bool

    var body: some View {
        VStack(spacing: 16) {
            Text("What's your name?").font(.title2.bold())
            Text("Your other devices and the people you share with will see it.")
                .multilineTextAlignment(.center)
                .foregroundStyle(.secondary)
                .accessibilityIdentifier("me-explainer")
            TextField("Name", text: $name)
                .textFieldStyle(.roundedBorder)
                .font(.title3)
                .focused($focused)
                .onSubmit(start)
                .accessibilityIdentifier("me-name-field")
            HStack {
                Button("Back", action: cancel)
                Spacer()
                Button("Start", action: start)
                    .buttonStyle(.borderedProminent)
                    .disabled(name.trimmingCharacters(in: .whitespaces).isEmpty)
                    .accessibilityIdentifier("me-start")
            }
        }
        .onAppear { focused = true }
    }

    private func start() {
        let trimmed = name.trimmingCharacters(in: .whitespaces)
        if !trimmed.isEmpty { store.startPrincipal(trimmed) }
    }
}

/// The confirmation after picking a device: it names the device's person before anything is asked.
struct PickedPrompt: View {
    @EnvironmentObject private var store: PhotoStore
    let node: PickedNode

    var body: some View {
        let device = Platform.deviceWord
        VStack(spacing: 16) {
            switch (node.principal, node.reach) {
            case (let person?, _):
                Text("\(node.name) belongs to \(person). Is this \(device) \(person)'s too?")
                    .font(.title3)
                    .multilineTextAlignment(.center)
                    .accessibilityIdentifier("picked-question")
                HStack {
                    Button("No") { store.unpick() }
                        .accessibilityIdentifier("picked-no")
                    Spacer()
                    Button("Yes, It's Mine") { store.confirmPicked() }
                        .buttonStyle(.borderedProminent)
                        .accessibilityIdentifier("picked-yes")
                }
            case (nil, .connected):
                Text("\(node.name) isn't set up for anyone yet. Set it up first, or choose I'm new here on this \(device).")
                    .multilineTextAlignment(.center)
                    .accessibilityIdentifier("picked-question")
                Button("Back") { store.unpick() }.accessibilityIdentifier("picked-no")
            case (nil, .away):
                ProgressView()
                Text("Looking for \(node.name)…")
                    .accessibilityIdentifier("picked-question")
                Button("Back") { store.unpick() }.accessibilityIdentifier("picked-no")
            }
        }
        .controlSize(.large)
        .padding(20)
        .background(.fill.quaternary, in: RoundedRectangle(cornerRadius: 14))
    }
}

/// Another device says this one is its person's; the answer is the person's.
struct IncomingWord: View {
    @EnvironmentObject private var store: PhotoStore
    let word: NoticeView

    var body: some View {
        let device = Platform.deviceWord
        HStack(alignment: .center, spacing: 12) {
            Image(systemName: "person.crop.circle.badge.questionmark")
                .font(.title2)
                .foregroundStyle(.tint)
            Text("\(word.name) says this \(device) belongs to \(word.principal ?? "its owner"). Is that right?")
                .frame(maxWidth: .infinity, alignment: .leading)
                .accessibilityIdentifier("vouched-\(word.name)")
            Button("No") { store.decline(word) }
                .accessibilityIdentifier("vouched-no-\(word.name)")
            Button("Yes, It's Mine") { store.accept(word) }
                .buttonStyle(.borderedProminent)
                .accessibilityIdentifier("vouched-yes-\(word.name)")
        }
        .padding(14)
        .background(.tint.opacity(0.12), in: RoundedRectangle(cornerRadius: 14))
    }
}

/// Another device asks to be one of this person's: shown above whatever screen is open.
private struct AskingWord: View {
    @EnvironmentObject private var store: PhotoStore
    let asker: NoticeView
    let me: String

    var body: some View {
        HStack(spacing: 12) {
            Image(systemName: "plus.circle").font(.title2).foregroundStyle(.tint)
            Text("\(asker.name) wants to be one of \(me)'s devices.")
                .frame(maxWidth: .infinity, alignment: .leading)
                .accessibilityIdentifier("asking-\(asker.name)")
            Button("This Is Mine Too") { store.vouch(asker: asker) }
                .buttonStyle(.borderedProminent)
                .accessibilityIdentifier("vouch-asker-\(asker.name)")
        }
        .padding(14)
        .background(.tint.opacity(0.12), in: RoundedRectangle(cornerRadius: 14))
    }
}

/// The prompts another device can raise, as banners at the top of the window.
struct Prompts: View {
    @EnvironmentObject private var store: PhotoStore

    var body: some View {
        let words = store.showsWelcome ? [] : store.snapshot?.vouchedForMe ?? []
        let asking = store.snapshot?.asking ?? []
        if !words.isEmpty || (!asking.isEmpty && store.snapshot?.me != nil) {
            VStack(spacing: 8) {
                ForEach(words, id: \.peer) { IncomingWord(word: $0) }
                if let me = store.snapshot?.me {
                    ForEach(asking, id: \.peer) { AskingWord(asker: $0, me: me.name) }
                }
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 8)
            .background(.bar)
        }
    }
}
