package dev.rapina.herdrpocket;

import java.io.FilterInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/**
 * A media body that already starts at the first byte of the requested range.
 *
 * <p>WebView applies the Range header of an intercepted request itself by skipping that many
 * bytes of the returned stream. The bridge answers from the range start, so without this
 * wrapper every seek skipped twice as far: the player got the wrong part of the file, and
 * ranges past the middle failed.
 */
final class RangeStream extends FilterInputStream {
    private static final Pattern RANGE = Pattern.compile("bytes=([0-9]+)-[0-9]*");
    private long unskipped;

    RangeStream(InputStream body, long start) {
        super(body);
        unskipped = Math.max(start, 0);
    }

    /** The first byte of a {@code bytes=first-[last]} range, or 0 for anything else. */
    static long start(String range) {
        Matcher match = range == null ? null : RANGE.matcher(range);
        if (match == null || !match.matches()) return 0;
        try {
            return Long.parseLong(match.group(1));
        } catch (NumberFormatException tooLong) {
            return 0;
        }
    }

    @Override public long skip(long count) throws IOException {
        if (unskipped == 0) return super.skip(count);
        long skipped = Math.min(Math.max(count, 0), unskipped);
        unskipped -= skipped;
        return skipped;
    }

    // WebView compares a positive available() with the requested range, which would
    // measure the range against the buffered part of the body.
    @Override public int available() throws IOException {
        return unskipped > 0 ? 0 : super.available();
    }
}
