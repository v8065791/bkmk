;;; bkmk-linkding-test.el --- Tests for bkmk-linkding -*- lexical-binding: t; -*-

;;; Commentary:

;; Unit tests for folder encoding, filtering, and pagination safety.

;;; Code:

(require 'ert)
(require 'bkmk-linkding)

(defun bkmk-linkding-test--bookmark (id tags)
  "Build a test bookmark with ID and TAGS."
  (bkmk-linkding--bookmark-create
   :id id :url (format "https://example.com/%d" id)
   :title (format "Bookmark %d" id) :description "" :tags tags))

(ert-deftest bkmk-linkding-folder-codec-matches-rust-client ()
  (should (equal (bkmk-linkding--encode-folder '("My Music" "v1.0"))
                 "folder.my-music.v1_0"))
  (let ((bookmark (bkmk-linkding-test--bookmark
                   1 '("music" "folder.my-music.rock"))))
    (should (equal (bkmk-linkding--folder-path bookmark)
                   '("my-music" "rock")))
    (should (equal (bkmk-linkding--user-tags bookmark) '("music")))))

(ert-deftest bkmk-linkding-folder-tree-infers-parents ()
  (let ((bkmk-linkding--bookmarks
         (list (bkmk-linkding-test--bookmark 1 '("folder.dev.rust"))
               (bkmk-linkding-test--bookmark 2 '("folder.music")))))
    (should (equal (bkmk-linkding--all-folders)
                   '(("dev") ("dev" "rust") ("music"))))))

(ert-deftest bkmk-linkding-folder-prefix-renames-descendants ()
  (should (equal (bkmk-linkding--replace-folder-prefix
                  '("dev" "rust" "web") '("dev" "rust") '("code"))
                 '("code" "web")))
  (should-not (bkmk-linkding--replace-folder-prefix
               '("development") '("dev") '("code"))))

(ert-deftest bkmk-linkding-filters-folders-tags-and-unfiled ()
  (let* ((one (bkmk-linkding-test--bookmark 1 '("folder.dev.rust" "lang")))
         (two (bkmk-linkding-test--bookmark 2 '("lang")))
         (bkmk-linkding--bookmarks (list one two)))
    (let ((bkmk-linkding--filter 'folder)
          (bkmk-linkding--filter-value '("dev" "rust")))
      (should (equal (bkmk-linkding--visible-bookmarks) (list one))))
    (let ((bkmk-linkding--filter 'tag)
          (bkmk-linkding--filter-value "lang")
          (bkmk-linkding--tag-folder-scope nil))
      (should (= (length (bkmk-linkding--visible-bookmarks)) 2)))
    (let ((bkmk-linkding--filter 'unfiled))
      (should (equal (bkmk-linkding--visible-bookmarks) (list two))))))

(ert-deftest bkmk-linkding-tags-and-tag-filter-honor-folder-scope ()
  (let* ((rust (bkmk-linkding-test--bookmark
                1 '("folder.dev.rust" "lang" "systems")))
         (web (bkmk-linkding-test--bookmark
               2 '("folder.dev.web" "frontend")))
         (bkmk-linkding--bookmarks (list rust web))
         (bkmk-linkding--tag-folder-scope '("dev" "rust")))
    (should (equal (bkmk-linkding--all-tags) '("lang" "systems")))
    (let ((bkmk-linkding--filter 'tag)
          (bkmk-linkding--filter-value "lang"))
      (should (equal (bkmk-linkding--visible-bookmarks) (list rust))))))

(ert-deftest bkmk-linkding-parent-folder-aggregates-descendants ()
  (let* ((rust (bkmk-linkding-test--bookmark
                1 '("folder.dev.rust" "lang")))
         (web (bkmk-linkding-test--bookmark
               2 '("folder.dev.web" "frontend")))
         (other (bkmk-linkding-test--bookmark 3 '("folder.music")))
         (bkmk-linkding--bookmarks (list rust web other))
         (bkmk-linkding--filter 'folder)
         (bkmk-linkding--filter-value '("dev")))
    (should (equal (bkmk-linkding--visible-bookmarks) (list rust web)))))

(ert-deftest bkmk-linkding-folder-tree-is-collapsed-by-default ()
  (let ((bkmk-linkding--expanded-folders nil))
    (should (bkmk-linkding--folder-visible-p '("dev")))
    (should-not (bkmk-linkding--folder-visible-p '("dev" "rust"))))
  (let ((bkmk-linkding--expanded-folders '(("dev"))))
    (should (bkmk-linkding--folder-visible-p '("dev" "rust")))))

(ert-deftest bkmk-linkding-rejects-cross-origin-urls ()
  (let ((bkmk-linkding-url "https://links.example:8443"))
    (should (bkmk-linkding--same-origin-p
             "https://links.example:8443/api/bookmarks/"))
    (should-not (bkmk-linkding--same-origin-p
                 "https://attacker.example/api/bookmarks/"))))

(ert-deftest bkmk-linkding-request-binds-method-auth-and-json ()
  (let ((bkmk-linkding-url "https://links.example")
        captured)
    (cl-letf (((symbol-function 'bkmk-linkding--token) (lambda () "secret"))
              ((symbol-function 'url-retrieve-synchronously)
               (lambda (url &rest _)
                 (setq captured
                       (list url url-request-method
                             url-request-extra-headers url-request-data))
                 (let ((buffer (generate-new-buffer " *linkding-test*")))
                   (with-current-buffer buffer
                     (set (make-local-variable 'url-http-response-status) 200)
                     (insert "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n")
                     (insert "{\"id\":7}"))
                   buffer))))
      (should (equal (bkmk-linkding--request
                      "POST" "https://links.example/api/bookmarks/"
                      '((url . "https://example.com")))
                     '((id . 7))))
      (should (equal (nth 1 captured) "POST"))
      (should (equal (cdr (assoc "Authorization" (nth 2 captured)))
                     "Token secret"))
      (should (string-match-p "example.com" (decode-coding-string
                                              (nth 3 captured) 'utf-8))))))

(ert-deftest bkmk-linkding-reuses-private-bkmk-config ()
  (let ((file (make-temp-file "bkmk-config-")))
    (unwind-protect
        (progn
          (set-file-modes file #o600)
          (with-temp-file file
            (insert "backend=linkding\nlinkding_token=test-token\n"))
          (let ((bkmk-linkding-bkmk-config-file file))
            (should (equal (bkmk-linkding--token-from-bkmk-config)
                           "test-token"))))
      (delete-file file))))

(provide 'bkmk-linkding-test)
;;; bkmk-linkding-test.el ends here
