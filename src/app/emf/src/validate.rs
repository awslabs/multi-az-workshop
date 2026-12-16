// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The specification's rules, as the official libraries' validators apply them.

use crate::{Error, limits::*};

fn printable_ascii(s: &str) -> bool {
    s.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

pub fn namespace(namespace: &str) -> Result<(), Error> {
    let err = |why| Err(Error::Namespace(namespace.to_string(), why));
    if namespace.trim().is_empty() {
        return err("must include a non-whitespace character");
    }
    if namespace.len() > MAX_NAMESPACE_LENGTH {
        return err("longer than 256 characters");
    }
    // The official libraries' pattern: ^[a-zA-Z0-9._#:/-]+$
    if !namespace.bytes().all(|b| b.is_ascii_alphanumeric() || b"._#:/-".contains(&b)) {
        return err("may hold only letters, digits and . _ # : / -");
    }
    Ok(())
}

pub fn dimension(name: &str, value: &str) -> Result<(), Error> {
    let err = |why| Err(Error::Dimension(name.to_string(), why));
    if name.trim().is_empty() {
        return err("the name must include a non-whitespace character");
    }
    if value.trim().is_empty() {
        return err("the value must include a non-whitespace character");
    }
    if name.len() > MAX_DIMENSION_NAME_LENGTH {
        return err("the name is longer than 250 characters");
    }
    if value.len() > MAX_DIMENSION_VALUE_LENGTH {
        return err("the value is longer than 1024 characters");
    }
    if !printable_ascii(name) {
        return err("the name holds a character that isn't printable ASCII");
    }
    if !printable_ascii(value) {
        return err("the value holds a character that isn't printable ASCII");
    }
    if name.starts_with(':') {
        return err("the name starts with ':'");
    }
    Ok(())
}

pub fn metric(name: &str, value: f64) -> Result<(), Error> {
    let err = |why| Err(Error::Metric(name.to_string(), why));
    if name.trim().is_empty() {
        return err("the name must include a non-whitespace character");
    }
    if name.len() > MAX_METRIC_NAME_LENGTH {
        return err("the name is longer than 1024 characters");
    }
    if !value.is_finite() {
        return err("the value must be finite");
    }
    Ok(())
}

pub fn property(name: &str) -> Result<(), Error> {
    if name == "_aws" {
        return Err(Error::Property(name.to_string(), "_aws is the EMF metadata member"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespaces() {
        assert!(namespace("multi-az-workshop/frontend").is_ok());
        assert!(namespace("a.b_c#d:e/f-g").is_ok());
        assert!(namespace(" ").is_err());
        assert!(namespace("has space").is_err());
        assert!(namespace(&"n".repeat(257)).is_err());
    }

    #[test]
    fn dimensions() {
        assert!(dimension("AZ-ID", "use2-az2").is_ok());
        assert!(dimension(":x", "v").is_err());
        assert!(dimension("x", " ").is_err());
        assert!(dimension("x", "é").is_err());
        assert!(dimension(&"n".repeat(251), "v").is_err());
        assert!(dimension("n", &"v".repeat(1025)).is_err());
    }

    #[test]
    fn metrics() {
        assert!(metric("Latency", 1.5).is_ok());
        assert!(metric("Latency", f64::NAN).is_err());
        assert!(metric("Latency", f64::INFINITY).is_err());
        assert!(metric("", 1.0).is_err());
    }

    #[test]
    fn properties() {
        assert!(property("_aws").is_err());
        assert!(property("RequestId").is_ok());
    }
}
