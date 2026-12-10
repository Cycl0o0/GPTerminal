//! The text of an HTML page as a reader sees it: what stands in the body,
//! one line per block, without scripts, styles and the other content a
//! browser does not show as text. 3.x kept all of that, and a page's
//! JavaScript used up what the model was shown.

use scraper::{Html, Node, Selector};

/// Elements whose content is not text of the page.
const UNREAD: [&str; 9] = [
    "head", "script", "style", "noscript", "template", "svg", "iframe", "object", "select",
];

/// Elements that start on a line of their own and end it.
const BLOCKS: [&str; 38] = [
    "address",
    "article",
    "aside",
    "blockquote",
    "br",
    "caption",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "li",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "summary",
    "table",
    "tbody",
    "tfoot",
    "thead",
    "tr",
    "ul",
];

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Page {
    pub title: Option<String>,
    pub text: String,
}

/// Reads `document`. Anything is a document to an HTML parser, so this
/// cannot fail; a page without text gives an empty one.
pub(super) fn page(document: &str) -> Page {
    let html = Html::parse_document(document);
    let title = Selector::parse("head > title")
        .ok()
        .and_then(|title| html.select(&title).next())
        .map(|title| squeezed(&title.text().collect::<String>()))
        .filter(|title| !title.is_empty());

    let mut text = Text::default();
    let root = html.tree.root();
    let mut node = root;
    // Walked with a cursor, not by recursion: how deep a page nests its
    // elements is up to whoever wrote it.
    'walk: loop {
        let entered = match node.value() {
            Node::Text(piece) => {
                text.write(piece);
                false
            }
            Node::Element(element) => text.open(element.name()),
            Node::Document | Node::Fragment => true,
            _ => false,
        };
        if entered {
            if let Some(child) = node.first_child() {
                node = child;
                continue;
            }
            if let Node::Element(element) = node.value() {
                text.close(element.name());
            }
        }
        loop {
            if node == root {
                break 'walk;
            }
            if let Some(sibling) = node.next_sibling() {
                node = sibling;
                break;
            }
            let Some(parent) = node.parent() else {
                break 'walk;
            };
            node = parent;
            if let Node::Element(element) = node.value() {
                text.close(element.name());
            }
        }
    }
    Page {
        title,
        text: text.out.trim().to_owned(),
    }
}

/// `text` with every run of white space as one space.
fn squeezed(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Default)]
struct Text {
    out: String,
    /// White space was read since the last character written.
    space: bool,
    /// Open `pre` elements, inside which white space is kept.
    preformatted: usize,
}

impl Text {
    /// Whether the element's content is to be read.
    fn open(&mut self, name: &str) -> bool {
        if UNREAD.contains(&name) {
            return false;
        }
        if BLOCKS.contains(&name) {
            self.end_line();
        } else if matches!(name, "td" | "th") {
            self.space = true;
        }
        if name == "pre" {
            self.preformatted += 1;
        }
        true
    }

    fn close(&mut self, name: &str) {
        if name == "pre" {
            self.preformatted = self.preformatted.saturating_sub(1);
        }
        if BLOCKS.contains(&name) {
            self.end_line();
        }
    }

    fn write(&mut self, piece: &str) {
        if self.preformatted > 0 {
            self.out.push_str(piece);
            return;
        }
        for c in piece.chars() {
            if c.is_whitespace() {
                self.space = true;
                continue;
            }
            if self.space && !self.out.is_empty() && !self.out.ends_with('\n') {
                self.out.push(' ');
            }
            self.space = false;
            self.out.push(c);
        }
    }

    fn end_line(&mut self) {
        self.space = false;
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_of_a_page_is_its_headings_and_paragraphs() {
        let read = page("<html><body><h1>Hello</h1><p>world</p></body></html>");
        assert_eq!(read.text, "Hello\nworld");
        assert_eq!(read.title, None);
    }

    #[test]
    fn scripts_styles_and_the_head_are_not_text() {
        let read = page(
            "<html><head><title> T \n page</title><style>.a{color:red}</style>\
             <script>var x = 1;</script></head>\
             <body><noscript>enable scripts</noscript><template><p>unused</p></template>\
             <p>Hello</p><script>track()</script><p>world</p></body></html>",
        );
        assert_eq!(read.title.as_deref(), Some("T page"));
        assert_eq!(read.text, "Hello\nworld");
    }

    #[test]
    fn inline_elements_stay_on_their_line_and_white_space_is_squeezed() {
        let read = page(
            "<p>The <b>quick</b>\n   brown <a href='/fox'>fox</a>.</p>\
             <ul><li>one</li><li>two</li></ul>\
             <table><tr><th>Name</th><th>Size</th></tr><tr><td>a.txt</td><td>12</td></tr></table>",
        );
        assert_eq!(
            read.text,
            "The quick brown fox.\none\ntwo\nName Size\na.txt 12"
        );
    }

    #[test]
    fn preformatted_text_keeps_its_lines() {
        let read = page("<p>Run:</p><pre>make\n  install</pre><p>done</p>");
        assert_eq!(read.text, "Run:\nmake\n  install\ndone");
    }

    #[test]
    fn deep_nesting_and_text_without_markup_are_read() {
        let nested = format!("{}deep{}", "<div>".repeat(5000), "</div>".repeat(5000));
        assert_eq!(page(&nested).text, "deep");
        assert_eq!(page("just words").text, "just words");
        assert_eq!(page("").text, "");
    }
}
