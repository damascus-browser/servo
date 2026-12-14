/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

pub(crate) mod backend;
#[expect(
    clippy::module_inception,
    reason = "The interface name is WebTransport"
)]
pub(crate) mod webtransport;
pub(crate) use webtransport::{WebTransport, WebTransportSink};
pub(crate) mod webtransportbidirectionalstream;
pub(crate) mod webtransportdatagramduplexstream;
pub(crate) mod webtransportdatagramswritable;
pub(crate) mod webtransporterror;
pub(crate) mod webtransportreceivestream;
pub(crate) mod webtransportsendstream;
