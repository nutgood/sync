import Foundation

/// Text being edited in the app, kept apart from the view that shows it.
/// It stays in memory only. Never write unsaved text to disk in the clear.
package struct TextDraft {
    package static let limit = 131_072
    package let item: Item
    package var text: String
    private var original: String
    /// The worker's edit base. It ends with the session that issued it.
    package private(set) var token: String?
    package private(set) var version: String?
    /// The file changed while no edit base protected this text.
    package private(set) var replaced = false

    package init(item: Item, version: String, token: String, text: String) {
        self.item = item
        self.version = version
        self.token = token
        self.text = text
        original = text
    }

    package var edited: Bool { !text.utf8.elementsEqual(original.utf8) }
    package var tooLarge: Bool { text.utf8.count > Self.limit }
    package var attached: Bool { token != nil }

    /// What survives the end of a session. Unchanged text is only a copy of
    /// the file and must go with the rest of the account's contents.
    package static func surviving(_ draft: TextDraft?) -> TextDraft? {
        guard var draft, draft.edited else { return nil }
        draft.token = nil
        draft.version = nil
        draft.replaced = false
        return draft
    }

    /// Continue with a new edit base only if the file still holds the text
    /// this draft started from. Otherwise saving would undo someone's edit.
    package mutating func attach(token: String, contents: String, version: String) {
        self.version = version
        // A save can succeed without its reply arriving before a disconnect.
        let saved = contents.utf8.elementsEqual(text.utf8)
        if saved || contents.utf8.elementsEqual(original.utf8) {
            original = contents
            self.token = token
            replaced = false
        } else {
            self.token = nil
            replaced = true
        }
    }

    package mutating func saved() { original = text }
}
