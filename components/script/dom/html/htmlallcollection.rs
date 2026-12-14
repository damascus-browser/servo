/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::{JSContext, NoGC};
use script_bindings::reflector::{Reflector, reflect_dom_object};
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::HTMLAllCollectionBinding::HTMLAllCollectionMethods;
use crate::dom::bindings::codegen::Bindings::HTMLCollectionBinding::HTMLCollectionMethods;
use crate::dom::bindings::codegen::UnionTypes::HTMLCollectionOrElement;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::html::htmlcollection::{CollectionFilter, HTMLCollection};
use crate::dom::node::Node;
use crate::dom::window::Window;

#[derive(JSTraceable, MallocSizeOf)]
struct AllElementsFilter;

impl CollectionFilter for AllElementsFilter {
    fn filter(&self, _elem: &Element, _root: &Node) -> bool {
        true
    }
}

#[derive(JSTraceable, MallocSizeOf)]
struct NamedElementsFilter {
    #[no_trace]
    name: Atom,
}

impl CollectionFilter for NamedElementsFilter {
    fn filter(&self, elem: &Element, _root: &Node) -> bool {
        if elem.get_id().is_some_and(|id| id == self.name) {
            return true;
        }
        elem.get_name().is_some_and(|name| name == self.name)
    }
}

#[dom_struct]
pub(crate) struct HTMLAllCollection {
    reflector_: Reflector,
    collection: Dom<HTMLCollection>,
    root: Dom<Node>,
}

impl HTMLAllCollection {
    fn new_inherited(root: &Node, collection: &HTMLCollection) -> Self {
        Self {
            reflector_: Reflector::new(),
            collection: Dom::from_ref(collection),
            root: Dom::from_ref(root),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, window: &Window, document: &Document) -> DomRoot<Self> {
        let root = document.upcast::<Node>();
        let collection = HTMLCollection::new(cx, window, root, Box::new(AllElementsFilter));
        reflect_dom_object(cx, Box::new(Self::new_inherited(root, &collection)), window)
    }

    fn named_item_inner(
        &self,
        cx: &mut JSContext,
        name: DOMString,
    ) -> Option<HTMLCollectionOrElement> {
        if name.is_empty() {
            return None;
        }
        let atom = Atom::from(name);
        let matches: Vec<DomRoot<Element>> = self
            .collection
            .elements_iter(cx.no_gc())
            .filter(|elem| {
                elem.get_id().is_some_and(|id| id == atom) ||
                    elem.get_name().is_some_and(|n| n == atom)
            })
            .take(2)
            .map(|e| e.as_rooted())
            .collect();

        match matches.len() {
            0 => None,
            1 => Some(HTMLCollectionOrElement::Element(matches.into_iter().next().unwrap())),
            _ => {
                let global = self.global();
                let sub = HTMLCollection::new(
                    cx,
                    global.as_window(),
                    &self.root,
                    Box::new(NamedElementsFilter { name: atom }),
                );
                Some(HTMLCollectionOrElement::HTMLCollection(sub))
            },
        }
    }
}

impl HTMLAllCollectionMethods<crate::DomTypeHolder> for HTMLAllCollection {
    /// <https://html.spec.whatwg.org/multipage/common-dom-interfaces.html#dom-htmlallcollection-length>
    fn Length(&self, cx: &JSContext) -> u32 {
        self.collection.Length(cx)
    }

    /// <https://html.spec.whatwg.org/multipage/common-dom-interfaces.html#dom-htmlallcollection-indexed-getter>
    fn IndexedGetter(&self, cx: &JSContext, index: u32) -> Option<DomRoot<Element>> {
        self.collection.IndexedGetter(cx, index)
    }

    /// <https://html.spec.whatwg.org/multipage/common-dom-interfaces.html#dom-htmlallcollection-nameditem>
    fn NamedItem(&self, cx: &mut JSContext, name: DOMString) -> Option<HTMLCollectionOrElement> {
        self.named_item_inner(cx, name)
    }

    /// <https://html.spec.whatwg.org/multipage/common-dom-interfaces.html#dom-htmlallcollection-named-getter>
    fn NamedGetter(&self, cx: &mut JSContext, name: DOMString) -> Option<HTMLCollectionOrElement> {
        self.named_item_inner(cx, name)
    }

    /// <https://html.spec.whatwg.org/multipage/common-dom-interfaces.html#dom-htmlallcollection-item>
    fn Item(
        &self,
        cx: &mut JSContext,
        name_or_index: Option<DOMString>,
    ) -> Option<HTMLCollectionOrElement> {
        let key = name_or_index?;
        if let Ok(index) = key.str().parse::<u32>() {
            return self
                .collection
                .elements_iter(cx.no_gc())
                .nth(index as usize)
                .map(|e| HTMLCollectionOrElement::Element(e.as_rooted()));
        }
        self.named_item_inner(cx, key)
    }

    /// <https://html.spec.whatwg.org/multipage/common-dom-interfaces.html#dom-htmlallcollection-supported-property-names>
    fn SupportedPropertyNames(&self, no_gc: &NoGC) -> Vec<DOMString> {
        self.collection.SupportedPropertyNames(no_gc)
    }
}
