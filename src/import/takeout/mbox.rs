/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: Apache-2.0 OR MIT
 */

use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::Path;
use std::str;

use time::{Date, Month, OffsetDateTime, Time, UtcOffset};

use crate::error::Error;
use crate::sync::dates::{MissingDate, Rfc3339};

pub struct MessageIterator<T> {
    reader: T,
    message: Option<Message>,
    /// Whether the line before the current one was empty, as the line before
    /// an mbox separator is. True at the start of the file.
    after_blank: bool,
    /// The line after the current one, once `is_separator` had to look at it.
    peeked: Option<io::Result<Vec<u8>>>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Message {
    internal_date: u64,
    contents: Vec<u8>,
}

impl<T> MessageIterator<T>
where
    T: BufRead,
{
    pub fn new(reader: T) -> MessageIterator<T> {
        MessageIterator {
            reader,
            message: None,
            after_blank: true,
            peeked: None,
        }
    }
}

impl MessageIterator<BufReader<File>> {
    pub fn open(path: &Path) -> Result<Self, Error> {
        File::open(path)
            .map(|file| MessageIterator::new(BufReader::new(file)))
            .map_err(|e| Error::Partial(format!("open {path:?}: {e}")))
    }
}

impl<T> Iterator for MessageIterator<T>
where
    T: BufRead,
{
    type Item = io::Result<Message>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut line = Vec::with_capacity(80);

        loop {
            match self.read_line(&mut line) {
                Ok(()) if line.is_empty() => return self.message.take().map(Ok),
                Ok(()) => {}
                Err(e) => return Some(Err(e)),
            }

            if let Some(envelope) = line.strip_prefix(b"From ")
                && self.is_separator(envelope)
            {
                let finished = self.message.take().map(Ok);
                self.message = Some(Message::from_envelope(envelope));
                self.after_blank = false;
                if finished.is_some() {
                    return finished;
                }
                line.clear();
                continue;
            }
            self.after_blank = matches!(line.as_slice(), b"\n" | b"\r\n");

            if let Some(message) = &mut self.message {
                match line.split_first() {
                    Some((b'>', unquoted)) if Message::is_quoted_from(unquoted) => {
                        message.contents.extend_from_slice(unquoted);
                    }
                    _ => message.contents.extend_from_slice(&line),
                }
            }
            line.clear();
        }
    }
}

impl<T> MessageIterator<T>
where
    T: BufRead,
{
    /// Reads the next line into the empty `line`, left empty at the end.
    fn read_line(&mut self, line: &mut Vec<u8>) -> io::Result<()> {
        match self.peeked.take() {
            Some(peeked) => *line = peeked?,
            None => {
                self.reader.read_until(b'\n', line)?;
            }
        }
        Ok(())
    }

    /// Whether a line starting with "From " starts a new message. Writers
    /// that do not quote body lines (mboxo, mboxcl2) leave "From the desk of
    /// ..." in a message's text, which is not one: a separator follows an
    /// empty line and has a date in its envelope. One with no empty line
    /// before it, or no date that can be read, needs a header after it and an
    /// envelope that does not read as a sentence: a lone sender, or, after an
    /// empty line, one with a time of day.
    fn is_separator(&mut self, envelope: &[u8]) -> bool {
        // The first one starts the first message: there is none to belong to.
        if self.message.is_none() {
            return true;
        }
        let envelope = str::from_utf8(envelope).unwrap_or("");
        let dated = envelope
            .split_once(' ')
            .and_then(|(_, date)| EnvelopeDate::parse(date))
            .is_some();
        if dated && self.after_blank {
            return true;
        }
        // "From -" or a bare "From ", as some writers emit, has no date but
        // no words either, unlike a sentence that starts with "From".
        let bare = envelope.split_whitespace().nth(1).is_none();
        let timed = self.after_blank && EnvelopeDate::has_time_of_day(envelope);
        (dated || bare || timed) && self.next_line_is_header()
    }

    /// Whether the next line is a header field ("Name: value"). A link on a
    /// line of its own ("https://...") is not one.
    fn next_line_is_header(&mut self) -> bool {
        let reader = &mut self.reader;
        let peeked = self.peeked.get_or_insert_with(|| {
            let mut line = Vec::with_capacity(80);
            reader.read_until(b'\n', &mut line).map(|_| line)
        });
        let Ok(line) = peeked else {
            return true;
        };
        match line.iter().position(|&b| b == b':') {
            Some(colon) if colon > 0 => {
                line[..colon].iter().all(u8::is_ascii_graphic) && !line[colon..].starts_with(b"://")
            }
            _ => false,
        }
    }
}

impl Message {
    fn from_envelope(envelope: &[u8]) -> Self {
        let envelope = str::from_utf8(envelope).unwrap_or("");
        let date = envelope.split_once(' ').map_or("", |(_, rest)| rest);
        Self {
            internal_date: EnvelopeDate::parse(date).unwrap_or(0),
            contents: Vec::with_capacity(1024),
        }
    }

    fn is_quoted_from(mut line: &[u8]) -> bool {
        while let [b'>', rest @ ..] = line {
            line = rest;
        }
        line.starts_with(b"From ")
    }

    pub fn received_at(&self, date_header: Option<String>) -> String {
        if self.internal_date > 0 {
            return Rfc3339::from_unix(self.internal_date);
        }
        date_header.unwrap_or_else(|| MissingDate::Now.resolve())
    }

    pub fn contents(&self) -> &[u8] {
        &self.contents
    }
}

struct EnvelopeDate;

impl EnvelopeDate {
    fn parse(s: &str) -> Option<u64> {
        let mut parts = s.split_whitespace();
        let (month, day, time, offset, year) = match (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) {
            (Some(_), Some(month), Some(day), Some(time), Some(year), None, None) => {
                (month, day, time, None, year)
            }
            (Some(_), Some(month), Some(day), Some(time), Some(offset), Some(year), None) => {
                (month, day, time, Some(offset), year)
            }
            _ => return None,
        };

        let month = EnvelopeDate::month(month)?;
        let day: u8 = day.parse().ok()?;
        let (hour, minute, second) = EnvelopeDate::hms(time)?;
        let year: i32 = year.parse().ok()?;
        let offset = match offset {
            Some(offset) => EnvelopeDate::offset(offset)?,
            None => UtcOffset::UTC,
        };

        let date = Date::from_calendar_date(year, month, day).ok()?;
        let time = Time::from_hms(hour, minute, second).ok()?;
        let ts = OffsetDateTime::new_in_offset(date, time, offset).unix_timestamp();
        u64::try_from(ts).ok()
    }

    /// Whether a word after the sender is a time of day ("10:22" or
    /// "10:22:00"), as in dates written in a form `parse` does not read.
    fn has_time_of_day(envelope: &str) -> bool {
        envelope.split_whitespace().skip(1).any(|word| {
            let mut parts = word.split(':');
            let two_digits = |p: &str| p.len() == 2 && p.bytes().all(|b| b.is_ascii_digit());
            let count = parts.clone().count();
            (2..=3).contains(&count) && parts.all(two_digits)
        })
    }

    fn month(s: &str) -> Option<Month> {
        hashify::map_ignore_case!(s.as_bytes(), Month,
            "jan" => Month::January,
            "feb" => Month::February,
            "mar" => Month::March,
            "apr" => Month::April,
            "may" => Month::May,
            "jun" => Month::June,
            "jul" => Month::July,
            "aug" => Month::August,
            "sep" => Month::September,
            "oct" => Month::October,
            "nov" => Month::November,
            "dec" => Month::December,
        )
        .copied()
    }

    fn hms(s: &str) -> Option<(u8, u8, u8)> {
        let mut it = s.split(':');
        let h: u8 = it.next()?.parse().ok()?;
        let m: u8 = it.next()?.parse().ok()?;
        let sec: u8 = it.next()?.parse().ok()?;
        if it.next().is_some() {
            return None;
        }
        Some((h, m, sec))
    }

    fn offset(s: &str) -> Option<UtcOffset> {
        let (sign, digits) = match s.as_bytes() {
            [b'+', digits @ ..] => (1i8, digits),
            [b'-', digits @ ..] => (-1i8, digits),
            _ => return None,
        };
        let [h1, h2, m1, m2] = digits else {
            return None;
        };
        let hh: i8 = str::from_utf8(&[*h1, *h2]).ok()?.parse().ok()?;
        let mm: i8 = str::from_utf8(&[*m1, *m2]).ok()?.parse().ok()?;
        UtcOffset::from_hms(sign * hh, sign * mm, 0).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_ctime_envelope_parses() {
        let raw = b"From god@heaven.af.mil Sat Jan  3 01:05:34 1996\n\
            Message 1\n\
            \n\
            From cras@irccrew.org  Tue Jul 23 19:39:23 2002\n\
            Message 2\n\
            \n";
        let mut it = MessageIterator::new(&raw[..]);
        let m1 = it.next().unwrap().unwrap();
        assert_eq!(m1.internal_date, 820631134);
        assert_eq!(m1.contents(), b"Message 1\n\n");
        let m2 = it.next().unwrap().unwrap();
        assert_eq!(m2.internal_date, 1027453163);
        assert!(it.next().is_none());
    }

    #[test]
    fn unquoted_from_lines_in_a_body_stay_in_the_message() {
        let raw = b"From alice@example.com Mon Mar  4 10:22:00 2019\n\
            Subject: Notes\n\
            \n\
            Hi,\n\
            \n\
            From the desk of the editor, here are the notes.\n\
            From now on we meet on Mondays.\n\
            \n\
            From bob@example.com Tue Mar  5 09:00:00 2019\n\
            Subject: Second\n\
            \n\
            Short one.\n";
        let mut it = MessageIterator::new(&raw[..]);
        let alice = it.next().unwrap().unwrap();
        assert_eq!(
            alice.contents(),
            b"Subject: Notes\n\nHi,\n\nFrom the desk of the editor, here are the notes.\nFrom now on we meet on Mondays.\n\n"
        );
        let bob = it.next().unwrap().unwrap();
        assert!(bob.contents().starts_with(b"Subject: Second"));
        assert!(it.next().is_none());
    }

    #[test]
    fn separators_without_an_empty_line_before_them_still_split() {
        let raw = b"From a@b Mon Mar  4 10:22:00 2019\n\
            Subject: one\n\
            \n\
            body one\n\
            From c@d Tue Mar  5 09:00:00 2019\n\
            Subject: two\n\
            \n\
            body two\n";
        let mut it = MessageIterator::new(&raw[..]);
        assert!(
            it.next()
                .unwrap()
                .unwrap()
                .contents()
                .starts_with(b"Subject: one")
        );
        assert!(
            it.next()
                .unwrap()
                .unwrap()
                .contents()
                .starts_with(b"Subject: two")
        );
        assert!(it.next().is_none());
    }

    #[test]
    fn an_undated_separator_after_an_empty_line_splits_on_the_header_after_it() {
        let raw = b"From a@b Mon Mar  4 10:22:00 2019\n\
            Subject: one\n\
            \n\
            body one\n\
            \n\
            From MAILER-DAEMON\n\
            Subject: two\n\
            \n\
            body two\n";
        let mut it = MessageIterator::new(&raw[..]);
        assert!(
            it.next()
                .unwrap()
                .unwrap()
                .contents()
                .starts_with(b"Subject: one")
        );
        let two = it.next().unwrap().unwrap();
        assert_eq!(two.internal_date, 0);
        assert!(two.contents().starts_with(b"Subject: two"));
        assert!(it.next().is_none());
    }

    #[test]
    fn a_bare_separator_right_after_a_mime_boundary_splits() {
        let raw = b"From - Mon Mar  4 10:22:00 2019\n\
            Subject: one\n\
            \n\
            --b--\n\
            From -\n\
            Subject: two\n\
            \n\
            body two\n";
        let mut it = MessageIterator::new(&raw[..]);
        assert!(
            it.next()
                .unwrap()
                .unwrap()
                .contents()
                .starts_with(b"Subject: one")
        );
        assert!(
            it.next()
                .unwrap()
                .unwrap()
                .contents()
                .starts_with(b"Subject: two")
        );
        assert!(it.next().is_none());
    }

    fn contents_of(raw: &[u8], capacity: usize) -> Vec<Vec<u8>> {
        MessageIterator::new(BufReader::with_capacity(capacity, raw))
            .map(|m| m.unwrap().contents().to_vec())
            .collect()
    }

    #[test]
    fn a_from_sentence_followed_by_a_link_or_a_colon_stays_in_the_message() {
        for body in [
            "From the release notes\nhttps://example.com/notes/42\n",
            "From Reddit\nhttps://example.com/r/1\n",
            "From what I understood\nBudget: 4000 EUR\n",
        ] {
            let first = format!("Subject: one\n\nHi,\n\n{body}\nBye.\n\n");
            let raw = format!(
                "From a@b Mon Mar  4 10:22:00 2019\n{first}\
                 From c@d Tue Mar  5 09:00:00 2019\nSubject: two\n\nbody two\n"
            );
            let got = contents_of(raw.as_bytes(), 8192);
            assert_eq!(got.len(), 2, "{body:?}");
            assert_eq!(got[0], first.as_bytes());
        }
    }

    // Where the reader's buffer ends must not decide where a message ends.
    #[test]
    fn the_split_does_not_depend_on_the_buffer_size() {
        let raw = b"From a@b Mon Mar  4 10:22:00 2019\n\
            Subject: one\n\
            \n\
            From the desk of the editor, here are the notes.\n\
            Nothing special follows.\n\
            \n\
            From -\n\
            Subject: two\n\
            \n\
            body two\n";
        let whole = contents_of(raw, 8192);
        assert_eq!(whole.len(), 2);
        for capacity in 1..raw.len() {
            assert_eq!(contents_of(raw, capacity), whole, "capacity {capacity}");
        }
    }

    #[test]
    fn a_separator_with_an_unreadable_date_still_splits() {
        for date in [
            "Mon, 4 Mar 2019 10:22:00 +0000",
            "Mon Mar  4 10:22:00 CET 2019",
            "Mon Mar  4 10:22 2019",
        ] {
            let raw = format!(
                "From a@b Mon Mar  4 10:22:00 2019\nSubject: one\n\nbody one\n\n\
                 From c@d {date}\nSubject: two\n\nbody two\n"
            );
            assert_eq!(contents_of(raw.as_bytes(), 8192).len(), 2, "{date}");
        }
    }

    #[test]
    fn mboxrd_unescape_recovers_lines() {
        let raw = b"From a@b Tue Aug  6 13:34:34 2002\n\
            Message 3\n\
            >From hello\n\
            >>From world\n\
            >>>From test\n\
            \n";
        let m = MessageIterator::new(&raw[..]).next().unwrap().unwrap();
        assert_eq!(
            m.contents(),
            b"Message 3\nFrom hello\n>From world\n>>From test\n\n"
        );
    }

    #[test]
    fn mboxrd_leaves_non_from_lines_starting_with_gt_alone() {
        let raw = b"From a@b Mon Jan 15  15:30:00  2018\n\
            Message 4\n\
            > From\n\
            >F\n";
        let m = MessageIterator::new(&raw[..]).next().unwrap().unwrap();
        assert_eq!(m.contents(), b"Message 4\n> From\n>F\n");
    }

    #[test]
    fn takeout_envelope_with_utc_offset_parses() {
        let raw = b"From 1848707889910060830@xxx Thu Nov 13 20:20:33 +0000 2025\n\
            X-GM-THRID: 1848707889910060830\n\
            X-Gmail-Labels: Inbox,Opened\n\
            Subject: hi\n\
            \n\
            body\n";
        let m = MessageIterator::new(&raw[..]).next().unwrap().unwrap();
        assert_eq!(m.internal_date, 1763065233);
        assert!(m.contents().starts_with(b"X-GM-THRID:"));
    }

    #[test]
    fn takeout_envelope_with_negative_offset_applies_offset() {
        let raw = b"From x@y Thu Nov 13 12:20:33 -0800 2025\n\
            body\n";
        let m = MessageIterator::new(&raw[..]).next().unwrap().unwrap();
        assert_eq!(m.internal_date, 1763065233);
    }

    #[test]
    fn malformed_envelope_date_yields_zero_not_error() {
        let raw = b"From who knows what\nbody\n";
        let m = MessageIterator::new(&raw[..]).next().unwrap().unwrap();
        assert_eq!(m.internal_date, 0);
    }

    #[test]
    fn streams_multiple_takeout_format_messages() {
        let raw = b"From 1@xxx Thu Nov 13 20:20:33 +0000 2025\n\
            X-GM-THRID: 1\n\
            X-Gmail-Labels: Inbox\n\
            Subject: A\n\
            \n\
            body a\n\
            From 2@xxx Thu Nov 13 21:00:00 +0000 2025\n\
            X-GM-THRID: 2\n\
            X-Gmail-Labels: Sent,Archived\n\
            Subject: B\n\
            \n\
            body b\n";
        let parsed: Vec<_> = MessageIterator::new(&raw[..])
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(parsed.len(), 2);
        assert!(parsed[0].contents().starts_with(b"X-GM-THRID: 1"));
    }

    #[test]
    fn received_at_prefers_envelope_internal_date() {
        let raw = b"From x@y Thu Nov 13 20:20:33 +0000 2025\nbody\n";
        let m = MessageIterator::new(&raw[..]).next().unwrap().unwrap();
        let got = m.received_at(Some("2025-05-12T10:00:00+02:00".to_owned()));
        assert_eq!(got, "2025-11-13T20:20:33Z");
    }

    #[test]
    fn received_at_falls_back_to_date_header() {
        let raw = b"From who knows what\nbody\n";
        let m = MessageIterator::new(&raw[..]).next().unwrap().unwrap();
        let got = m.received_at(Some("2025-05-12T10:00:00+02:00".to_owned()));
        assert_eq!(got, "2025-05-12T10:00:00+02:00");
    }

    #[test]
    fn received_at_last_resort_is_now_in_rfc3339() {
        let raw = b"From who knows what\nbody\n";
        let m = MessageIterator::new(&raw[..]).next().unwrap().unwrap();
        let got = m.received_at(None);
        assert!(got.ends_with("Z") || got.contains("+") || got.contains("-"));
        assert!(got.contains("T"));
    }
}
