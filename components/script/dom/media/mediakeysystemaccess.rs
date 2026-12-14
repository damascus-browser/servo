/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::RootedPromise;
use crate::dom::bindings::codegen::Bindings::MediaKeySystemAccessBinding::{
    MediaKeySystemAccessMethods, MediaKeySystemConfiguration,
};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::globalscope::GlobalScope;
use crate::dom::media::clearkey::SelectedConfiguration;
use crate::dom::media::mediakeys::MediaKeys;
use crate::dom::promise::Promise;

#[dom_struct]
pub(crate) struct MediaKeySystemAccess {
    reflector_: Reflector,
    key_system: String,
    #[ignore_malloc_size_of = "ClearKey configuration"]
    #[no_trace]
    configuration: SelectedConfiguration,
}

impl MediaKeySystemAccess {
    fn new_inherited(key_system: String, configuration: SelectedConfiguration) -> Self {
        Self {
            reflector_: Reflector::new(),
            key_system,
            configuration,
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        key_system: String,
        configuration: SelectedConfiguration,
    ) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(Self::new_inherited(key_system, configuration)),
            global,
        )
    }
}

impl MediaKeySystemAccessMethods<crate::DomTypeHolder> for MediaKeySystemAccess {
    /// <https://w3c.github.io/encrypted-media/#dom-mediakeysystemaccess-keysystem>
    fn KeySystem(&self) -> DOMString {
        DOMString::from(self.key_system.as_str())
    }

    /// <https://w3c.github.io/encrypted-media/#dom-mediakeysystemaccess-getconfiguration>
    fn GetConfiguration(&self) -> MediaKeySystemConfiguration {
        self.configuration.to_webidl()
    }

    /// <https://w3c.github.io/encrypted-media/#dom-mediakeysystemaccess-createmediakeys>
    fn CreateMediaKeys(&self, cx: &mut CurrentRealm) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        let keys = MediaKeys::new(cx, &self.global(), self.key_system.clone());
        promise.resolve_native(cx, &keys);
        promise
    }
}
